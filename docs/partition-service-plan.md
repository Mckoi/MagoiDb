# Partition service: implementation plan

This is a plan for the third service: the partition service. It keeps, for each named
database, a commit log of B-tree roots, and decides which new roots may be added. It is
what lets several clients change the same database and see each other's changes.

Decisions that came from you are marked **(decided)**. Points you accepted when I
proposed them are marked **(agreed)**. Everything else is my choice, and the ones worth
your attention are listed in [Assumptions to confirm](#assumptions-to-confirm), each now
with your answer.

**Status:** implemented, every step of section 17. Where the code departs from this
plan, or adds to it, [Implementation notes](#implementation-notes) says so.

Four things go beyond what we discussed, or are easy to miss:

- **The committed root can differ from the root the client sent.** When the merge
  function merges, it builds a new root on top of the head. The reply carries that root,
  and the client must reopen its tree from it.
- **The client names its base.** A snapshot is only a root key and holds no link to the
  root it came from. So a commit says "this root, built on that entry", and the service
  checks the entry.
- **The commit log holds no-op entries as well as commits.** A new primary adds one entry
  that repeats the last root. Section 9 says why it is needed.
- **The set of servers that replicate a partition is fixed when it is created.**
  **(agreed)** A replica that comes back is repaired. Replacing one that is gone for
  good is left for later, because doing it safely is a protocol of its own (section 18).

## 1. Terms

| Term | Meaning |
| --- | --- |
| **Partition** | One named database: a name, a type and a commit log of roots. Your "named database partition". **(decided)** |
| **Type** | A string set when the partition is created. It selects the merge function. **(decided)** |
| **Partition server** | One running partition service. It holds the logs of many partitions, as primary for some and as replica for others. **(decided)** |
| **Commit log** | The ordered list of entries of one partition. Called "the log" below. The lookup service's own file is still called its journal. |
| **Entry** | One line of the log: an index and a root, plus the fields in section 3. |
| **Head** | The last committed entry. |
| **Base** | The entry a client's tree was built on. |
| **Proposal** | The root a client asks to have added. |
| **Merge function** | The code that approves, merges or rejects a proposal. One per type. **(decided)** |
| **Worker** | The thread that runs the merge function for one partition. **(decided)** |
| **Write set** | What one commit changed, written into the tree by the client for the merge function to read. |
| **Members** | The partition servers that hold one partition's log: one primary and the replicas. |
| **Epoch** | A number that goes up each time a primary is appointed. |

"Type" is a keyword in Rust, so the field is called `kind` in code and messages.

### What a partition is for **(decided)**

A partition is the unit inside which commits are checked. Its function sees every
commit to it, one at a time, so its rules hold across everything in the partition.
Nothing checks anything across two partitions. That is why it is called a partition and
not a database: an application chooses how much of its data one partition holds.

- **One partition with strict rules.** The whole database is one partition, and its
  type's function enforces the rules on every commit. Every commit passes through one
  worker, which limits the commit rate.
- **Many partitions as shards.** The data is spread over partitions. Each has its own
  primary and its own worker, so the commit rate grows with their number. The rules
  hold within each shard only. A change that touches two shards is two commits, and one
  can be added while the other is rejected.

The two settings are separate. The type decides how strict a partition is inside. The
number of partitions decides the throughput. A looser function in one partition rejects
fewer commits and does less work for each, but it does not lift the one-worker limit.

How an application decides which partition holds which data is outside this plan.

## 2. Overview

```
   client A                 client B
   (BTree on ClusterBlockStore, plus a PartitionClient)
      |   \                    /   |
      |    \   GetHead, Commit    |
      |     v                v    |
      |    partition server P1 (primary for "users-db")
      |      |  log service  <----->  worker thread for "users-db"
      |      |        |                     (BTree on its own ClusterBlockStore)
      |      |        | Append
      |      |        v
      |      |   partition servers P2, P3 (replicas)
      |      |
      |      +--- registers, heartbeats ---> lookup service
      |                                      (names the primary, issues epochs)
      v
   block servers (unchanged)
```

- **Any number of partition servers**, each tracking one or more partitions.
  **(decided)**
- **One primary per partition.** Every client that commits to a partition talks to its
  primary and to no other server. **(decided)**
- **The commit log is replicated** to the other members, and a replica takes over when the
  primary fails. **(decided)**
- **The merge function runs on the primary**, never on the client, and on its own
  thread. **(decided)**
- **The lookup service names the primary.** It is a single point of failure, which is
  accepted for the first version. **(agreed)**

How a commit works, in short:

1. The client asks the primary for the head and opens a `BTree` at that root.
2. It reads and edits the tree, then flushes. The new blocks are on the block servers,
   and only this client knows the new root.
3. It sends `Commit` with its base and the new root, and waits. **(decided: the client
   blocks)**
4. The primary hands the proposal to the partition's worker. The worker runs the
   merge function, which reads the trees and answers accept, merge or reject.
   **(decided: on every commit)**
5. On accept or merge, the primary appends an entry to its log and sends it to the
   replicas. When a majority of the members hold it, the entry is committed and the
   client is answered. **(decided: majority)**
6. On reject, nothing is added. The client's blocks become orphans.

## 3. Ids and the commit log

| Id | Width | Issued by | Notes |
| --- | --- | --- | --- |
| `partition_id` | 64 bits | lookup service | A counter. Names the partition in messages and file names. |
| `epoch` | 64 bits | lookup service | Per partition. Each appointment of a primary gets the next one. |
| `index` | 64 bits | the primary | The position of an entry in the log, from 1. |
| `commit_id` | 64 bits | the client | `[client_id: u32] [seq: u32]`. `client_id` comes from the lookup service's existing `RegisterClient`, so it is never reused. `seq` counts that client's commits. |

A name or a type is UTF-8 text of 1 to 255 bytes.

### Entries

```
entry:  [index: u64] [epoch: u64] [commit_id: u64] [has root: u8] [root: u128]
```

- `epoch` is the epoch of the primary that created the entry.
- `root` is a `BlockKey`. `has root` is 0 for the empty tree.
- A **no-op entry** has `commit_id` 0 and repeats the root of the entry before it.
- Index 0 is not stored. It stands for the empty tree, so a new partition's head is
  `(0, none)`.

The log keeps every entry. Any entry can be read by index, which is how a client
opens an older version of the database. **(agreed)**

### Partition metadata

Fixed when the partition is created, and held by the lookup service and by every
member:

- the name and the type
- the tree's caps: `max_leaf_size`, `max_branch_entries` and `max_root_entries`

The caps belong here because every tree in the log, and every tree a client builds
on one, must use the same caps. A client takes them from the partition and not from its
own settings.

## 4. Committing

### Messages between a client and the primary

| Message | Reply |
| --- | --- |
| `GetHead(partition_id)` | `Head(epoch, index, root)`, `NotPrimary` or `NotReady` |
| `GetEntry(partition_id, index)` | `Entry(index, root)` or `NotFound` |
| `Commit(partition_id, epoch, commit_id, base index, base root, root)` | `Committed(index, root)`, `CommitRejected(reason, head index, head root)`, `NotPrimary` or `NotReady` |

### What the primary does with a `Commit`

The checks are made in this order:

1. If this server is not the partition's primary, or the message's epoch is not the
   current one: `NotPrimary`. If the primary has not yet finished taking over (section
   9): `NotReady`.
2. If a committed entry carries this `commit_id`, anywhere in the log: reply
   `Committed` with that entry. This is what makes a resend safe. The primary keeps a
   map in memory from `commit_id` to index for this.
3. If this client's `seq` is not above the last one this primary gave a final answer
   for: send the stored answer again if it is the same commit, and otherwise ignore the
   message. Only final answers are stored. `Busy` and `Unavailable` are not, so a commit
   that got one of those is evaluated when it is sent again.
4. If the commit is queued, being evaluated, or appended but not yet committed: ignore
   the message. The answer will come.
5. If the base index is past the head, or the entry at that index holds a different
   root: `CommitRejected(UnknownBase)`.
6. If the base stopped being the head more than `max_base_age` ago:
   `CommitRejected(BaseTooOld)`. See "The age of a base" below.
7. If `max_queue` commits are already waiting: `CommitRejected(Busy)`.
8. Otherwise queue it.

Commits to one partition are evaluated one at a time, in the order they were queued.
For the commit at the front:

1. The primary sends the worker `Evaluate` (section 5) and waits for its `Verdict`.
2. **Accept or merge:** it appends an entry with the next index, the current epoch, the
   `commit_id` and the root from the verdict. It writes the entry to its log file,
   then sends it to the replicas.
3. When a majority of the members hold the entry, counting the primary, the entry is
   committed. The primary replies `Committed(index, root)` and moves to the next commit.
4. **Reject:** it replies `CommitRejected` with the reason and the current head, and
   moves to the next commit. Nothing is added to the log.

The primary does not start evaluating the next commit until the entry before it is
committed. So the head a worker is given is always a committed entry.

**"The base is the head"** means that the two have the same root. A no-op entry
repeats the root before it, so a client whose base sits just under a no-op entry is
still on the head.

### The age of a base **(decided: by time, not by count)**

A base is limited by how long it has been out of date, not by how many commits have
passed it. A count would reject ordinary transactions on a busy database, where
hundreds of commits can land in a second.

- **A base's age** is the time since the first commit entry after it was committed. A
  base that is still the head has no age, however long ago it was committed, so an idle
  database never rejects anyone.
- The primary keeps, in memory, the time at which it committed each entry. Times are
  the ones passed to its handlers.
- **After a change of primary** the new primary does not know when earlier entries were
  committed. It treats them all as committed at the moment it took over. So no
  transaction is rejected merely because the primary changed, and a base can live up to
  `max_base_age` longer than it otherwise would.
- The time is not stored in the entry. `Time` counts from when the network started, so
  it means nothing after a restart. Storing a real time is part of reclaiming space
  (section 18), which is what will need it.

The limit is not needed to evaluate a commit. The function compares the base with the
head directly (section 6), so its work does not grow with the number of entries in
between. The limit is there for reclaiming space, which will need to know that no
client is still building on a root older than some age, and that no base tree older
than that will be read.

### Why the epoch is in the message

Rule 3 keeps a small table in memory: for each client, the last `seq` that got a final
answer, and that answer. It stops a duplicated frame from being evaluated a second time
after its first copy was rejected. The table is lost when the primary changes.

The epoch closes that gap. A new primary has a new epoch, so it refuses any frame still
in flight from before the change. A client that never got an answer sends the commit
again on purpose, with the same `commit_id` and the new epoch, and rule 2 finds it if it
did land. A server that restarts is never primary again on its old epoch (section 9),
so the table and the epoch always go together.

### Rejections

| Reason | Meaning | Worth sending again? |
| --- | --- | --- |
| `Stale` | The default function: the base is not the head. | No. Start again from the new head. |
| `Conflict(detail)` | The type's function refused. `detail` is up to 1 KiB of bytes whose meaning belongs to the type. | No. |
| `UnknownBase` | The base is not an entry of this log. | No. |
| `BaseTooOld` | The base stopped being the head more than `max_base_age` ago. | No. |
| `Busy` | The queue is full. | Yes, same `commit_id`. |
| `Unavailable` | The worker could not read or write blocks in time. | Yes, same `commit_id`. |

### The fast path, recorded and not built

When the base is the head, nothing was committed in between, so there is nothing to
merge. The primary could then add the proposal without asking the worker at all. That
would skip the type's constraint checks, so the first version always runs the function.
**(decided)** The idea is kept in section 18.

## 5. The merge worker

A partition server is two kinds of thing:

- **The log service.** An ordinary `Service`: it never blocks, and it holds the
  logs, the queues, the replication state and the roles.
- **One worker for each partition it is primary for.** **(decided)** Each is a thread
  with a blocking loop, its own `ClusterBlockStore` and its own `BTree`.

The two talk only by messages, like any two services. So a worker could later run on
another machine without changing the protocol.

### Why it cannot be blocked

**(decided: independent, on its own thread.)** The third point below is my reading of
"impossible to block". **(agreed)**

- The log service never waits for a worker. It sends `Evaluate` and carries on
  handling replication, heartbeats and other partitions' commits.
- A worker never waits for the log service, or for another partition's worker.
- A worker's only waits are its own block reads and writes. Each is bounded by the block
  client's timeouts. If the job as a whole passes `evaluate_timeout`, the worker gives
  up and answers `Failed`, which the client sees as `Unavailable`.

### Starting and stopping

The log service starts a worker when it becomes primary for a partition and stops
it when it stops being primary. A `Service` cannot create a thread itself, because that
differs between the two networks. It is given a `WorkerHost`:

```rust
pub trait WorkerHost {
    type Endpoint: Endpoint + Send + 'static;

    /// Starts a thread running `body`, which is given two fresh endpoints.
    /// Returns the address of the first.
    fn start(&self, body: Box<dyn FnOnce(Self::Endpoint, Self::Endpoint) + Send>) -> NodeId;

    /// Closes the worker's endpoints. Its waits then end at once and it returns.
    fn stop(&self, worker: NodeId);
}
```

On `LocalNetwork` the host starts a `std::thread`. On `SimNetwork` it starts a hosted
thread (section 12). The host picks addresses that are not in use.

The log service calls the host from inside a handler, so neither call may wait.
`start` and `stop` only record the request. The network acts on it after the handler
has returned, and `stop` does not wait for the thread to finish. Stopping a partition
server stops its workers too.

A worker has two addresses: one for jobs, and one inside its block client. A job
message can then never be taken for the reply to a block request.

### Messages between the log service and its worker

| Message | Reply |
| --- | --- |
| `Evaluate(job, base, head, proposal)` | `Verdict(job, outcome)` |

- `base` and `head` are each `(index, root)`. `proposal` is the client's root.
- The entries between the base and the head are not sent. The function does not need
  them (section 6).
- `outcome` is `Accept`, `Merged(root)`, `Reject(reason)` or `Failed`.

The log service sends `Evaluate` again every `retry_interval` until the verdict
arrives. The worker keeps its last verdict and repeats it for a repeated job. If no
verdict has arrived after twice `evaluate_timeout`, the log service stops the worker,
starts a new one and rejects the commit as `Unavailable`.

### What the worker does with a job

```
evaluate(job):
  reopen the worker's BTree at the head's root, with the partition's caps
  outcome = function.evaluate(job, tree)
  Accept:  check that the base is the head; reply Accept
  Merge:   flush the tree; reply Merged(the flushed root)
  Reject:  discard the tree's pending changes; reply Reject(reason)
  on a block store error, or past evaluate_timeout: discard; reply Failed
```

The flush is finished, and so acknowledged by every block server in each block's set,
before the verdict is sent. A log entry therefore never names a root that cannot be
read.

## 6. Merge functions

```rust
pub struct Proposal {
    pub base: (u64, Snapshot),
    pub head: (u64, Snapshot),
    pub proposal: Snapshot,
}

pub enum Decision {
    /// Take the proposal's root as it is. Legal only when the base is the head.
    Accept,
    /// Take the tree the function has built on the head.
    Merge,
    Reject(RejectReason),
}

pub trait MergeFunction<S: BlockStore>: Send {
    /// `tree` is open at the head. The function reads any snapshot through it with
    /// the `_at` calls, and edits it to build a merged tree.
    fn evaluate(&mut self, job: &Proposal, tree: &mut BTree<S>) -> Result<Decision, BTreeError>;
}
```

- A function may keep state of its own between jobs (`&mut self`), such as a parsed
  schema.
- `Accept` when the base is not the head would drop everything committed since the
  base, so the worker turns it into `Failed` and reports the fault.
- A partition server holds a registry from type string to a factory for the function. A
  type it has no function for gets the default. That is always safe, because the default
  never merges.

### Three trees, and nothing in between **(decided)**

A function works from three trees: the base, the head and the proposal. It never reads
the entries between the base and the head, so its cost does not depend on how many
there are.

- **The proposal against the base** says what the client changed. The client declares
  this in its write set, below.
- **The head against the base** says whether anyone else changed the same things. The
  function asks this only about what the client touched, with `same_record_at` (section
  7), which compares one record in two trees without reading its leaves.
- **The head alone** answers constraints on the result, such as whether a key the
  client inserts already exists.

The base is needed, and the head alone is not enough. Where a record differs between
the head and the proposal, only the base tells whether the client changed it, someone
else did, or both.

### The default: `HeadOnly` **(decided)**

`Accept` if the base is the head. Otherwise `Reject(Stale)`.

### System keys **(decided)**

The top 65,536 record keys of every partition are reserved for the system:

```rust
pub const SYSTEM_KEYS: RangeInclusive<u128> = (u128::MAX - 0xFFFF)..=u128::MAX;
```

These are the keys whose upper 112 bits are all ones. Your figure, `MAX - 65536` to
`MAX`, is 65,537 keys. I have taken one fewer so that the range is a whole 16-bit
block, which makes the test a mask.

- Application data never uses a system key, in a partition of any type. That leaves
  room for later uses, such as a schema or a type's own bookkeeping, without changing
  existing databases.
- The reservation belongs to partitions, not to the B-tree. `BTree` stores any key, and
  a tree used outside a partition has no reserved keys.
- Nothing can check it on every write, since a client edits its tree alone. A function
  that reads declared changes rejects a commit that declares a system key as data.

### Write sets **(decided: in the tree)**

For a type that merges, the client writes into the tree itself what its commit changed.
The partition service does not read or understand this. It is a convention between a
type's clients and its function:

- **Where.** A reserved record, `WRITE_SET = RecordKey(u128::MAX)`, the last of the
  system keys above. Each commit overwrites it, and the older ones stay readable in the
  older snapshots, until space is reclaimed.
- **What it means.** What this commit changed, relative to its base.
- **Format.** Up to the type. A type whose rules depend on what was read, as some SQL
  rules do, keeps a read set here as well.
- **How a function uses it.** It reads the proposal's write set only. For each thing
  the set names, it checks the head against the base. It never reads the write set of
  another commit.
- **After a merge.** The function clones the proposal's write set onto the head, so
  the head's write set describes the commit that produced it. (`records` writes it
  again instead when it grafts an append, so that it says where the bytes landed: see
  below.)

The function believes what the proposal's write set says. A change the client leaves out
is published on `Accept` and silently dropped on `Merge`. The damage stops there: later
commits are checked against the trees themselves, not against what earlier clients
declared. Tests check declared changes against the trees (section 16). Checking it in
the service is section 18.

### A first merging type: `records`

A small type that exercises the whole merge path, and is the whole-record half of your
filesystem example:

- Its write set is a sorted list of the record keys the commit wrote, replaced or
  removed. A list that names a system key is `Reject(Conflict)`.
- For each key in the proposal's list, if `same_record_at(base, head, key)` is false,
  someone else changed that record: `Reject(Conflict)` with the first such key as the
  detail.
- Otherwise, for each key in the proposal's list, `clone_record(proposal, key)` onto the
  head. Then `clone_record(proposal, WRITE_SET)`. Then `Merge`.

**Extended by the append plan** (`docs/append-plan.md`, built on 19 November 2026).
The write set is now a sorted list of 25-byte entries, `[key u128][kind u8][value u64]`,
one for each record: replaced (kind 0, value 0), appended from the record's length in
the base (kind 1), or compacted up to it (kind 2). A list that does not decode, as
one in the old format of bare 16-byte keys does not, is a conflict with no detail. A record the head did
not change is still cloned whole, whatever its kind. An appended record the head did
change merges when the head and the proposal both kept the base's first `from` bytes
as the same leaves and holes: the proposal's bytes from `from` on are grafted after the
head's (`clone_suffix`), so concurrent appends land in commit order, and the write set
is written again with that `from` set to the record's length in the head. A compacted
record the head changed merges when it kept its length and the head kept the base's
bytes: the proposal's record is taken and the head's suffix grafted after it. Anything
else the head changed is a conflict, as before. The append plan's sections 6 to 8 give
the rules and the reasons.

In your example, with the tables as two records, client B's commit clones the `Notes`
record onto the head. The worker writes new branches and no leaves.

How a real data model lays tables, rows and indexes over records is outside this plan.
**(decided)** A model with one record per row leans on `clone_record`. A model with one
record per table has both sides changing the same record, and its function applies the
client's operations to the head again, which writes new leaves.

## 7. B-tree additions

Four additions to `BTree`. The `BlockStore` trait is not changed.

```rust
impl Snapshot {
    pub fn at(root: Option<BlockKey>) -> Self;
}

impl<S: BlockStore> BTree<S> {
    /// Drops pending changes and continues from `root`.
    pub fn reopen(&mut self, root: Option<BlockKey>);

    /// Makes record `key` in the working tree the same as it is in `from`, by
    /// pointing at the same leaves. If `from` has no such record, removes it.
    pub fn clone_record(&mut self, from: Snapshot, key: RecordKey) -> Result<(), BTreeError>;

    /// Whether record `key` is stored the same way in `a` and in `b`.
    pub fn same_record_at(&self, a: Snapshot, b: Snapshot, key: RecordKey) -> Result<bool, BTreeError>;
}
```

`reopen` is for the worker, which moves to a new head for each job, and for a client
after a commit that came back with a merged root.

### `same_record_at`

It answers "has this record changed between two versions?" without reading the record.
It compares the record's bottom-level entries in the two trees: the same leaves and
holes, with the same sizes, in the same order.

- **True means the bytes are equal.** Blocks never change, so the same leaves hold the
  same bytes. A record absent from both trees is the same.
- **False means it may have changed.** A record rewritten with the same bytes has new
  leaves and counts as changed. That errs on the side of a conflict.
- **A record nobody touched keeps its entries.** A flush merges leaves and tidies holes
  only within the record that was edited, and `clone_record` keeps the source's entries.
  So other clients' commits never make an untouched record look changed.
- **Cost.** It walks both trees to the record and reads branches only. A subtree that
  is the same block in both trees is skipped without being read. So the cost follows
  the size of the difference, not the size of the record.

A form over a range of keys, for a type that must know whether anything in a range
changed, is section 18.

### `clone_record` **(decided, whole records first)**

It works because a leaf holds bytes of exactly one record. A record in `from` is a run
of bottom-level entries: leaves, each a block key and a size, and holes. `clone_record`
removes the record's current range from the working tree and inserts those entries in
its place. The leaves are not read and no leaf is written. The flush then writes the
branches above them.

Two conditions, neither of which the tree can check:

- **One key space.** A block key taken from `from` must read back through this tree's
  store. Both trees are therefore on the same cluster, under one lookup service. The
  data can be on any block servers.
- **The same caps.** A leaf from a tree with a larger `max_leaf_size` would break this
  tree's limit. Partition metadata guarantees it.

Edge cases the implementation has to cover:

- **The flush must leave grafted entries alone.** Leaf merging and hole tidying act on
  changed bytes and their neighbours. A grafted leaf counts as untouched, or the flush
  would rewrite it.
- **A record with many leaves.** Its entries are inserted in runs, and a partial flush
  may happen between runs, as with a large `write`.
- **Failure.** A read error before the first run leaves the working tree unchanged. One
  between runs leaves the earlier runs pending, and the caller can `discard`.
- **Memory.** The entries of a run count against the budget like any dirty branch.
- **Holes.** They are cloned as holes.
- **An unchanged record.** Cloning a record that is already identical does the work
  anyway. Skipping subtrees that are the same block in both trees is left for later.

### The range form, recorded and not built **(agreed)**

`clone_range(from, key, offset, length)` would graft part of a record, for example the
rows one client appended to a table. The ends of the range usually fall inside leaves,
so the bytes at each end have to be rewritten into new leaves, and those can then need
merging with their neighbours. That is where the tricky cases are. It is in section 18.

## 8. Replication

Each member keeps, for each partition it holds, in one file:

- the highest epoch it has seen (its *promise*)
- the log's entries

The file is appended to and replayed at startup, in the same framing as the lookup
service's journal: `[payload length: u32] [checksum: u32] [payload]`. Replay stops at
the first record that is incomplete or fails its checksum. The record kinds are
`Meta` (name, type, caps), `Promise(epoch)`, `Entry` and `Truncate(length)`. A member
holds the whole log in memory as well.

### Messages between the primary and a replica

| Message | Reply |
| --- | --- |
| `Append(partition_id, epoch, from, previous epoch, entries)` | `Appended(epoch, length)`, `Mismatch(epoch, length)` or `Stale(promise)` |

`from` is the index of the first entry in the message, and `previous epoch` is the epoch
of the entry before it.

### What a replica does with an `Append`

1. If the message's epoch is below its promise: `Stale(promise)`. This is what stops a
   primary that has been replaced.
2. If the epoch is above its promise, it records the new promise first.
3. If it does not hold entry `from - 1`, or holds it with a different epoch:
   `Mismatch(its length)`.
4. For each entry in the message: if it holds an entry at that index with a different
   epoch, it removes that entry and everything after it. Then it appends the entry if it
   does not have it.
5. It writes the changes to its file, syncs it if `sync_log` is on, and replies
   `Appended(its length)`.

An entry is fixed by its index and epoch, since one epoch has one primary. So a
repeated or reordered `Append` changes nothing.

### What the primary does

- It tracks, for each replica, the next index to send. `Appended` moves it forward.
  `Mismatch` moves it back to the replica's length, or one entry earlier if it is
  already there.
- It sends at most `append_batch` entries in a message.
- Every `retry_interval` it sends each replica an `Append`, empty if there is nothing
  new. That is the resend for lost frames, and it is how a replica that has come back is
  found and brought up to date. **(decided: repair when a replica returns)**
- On `Stale` it stops being primary: it stops the worker and answers every queued commit
  with `NotPrimary`.

### When an entry is committed

An entry is committed when:

- a majority of the members hold it, counting the primary, **(decided)** and
- it is an entry of the current epoch, or it comes before one that is committed.

The second condition is the reason for no-op entries, and section 9 explains it.

## 9. Failover

The lookup service decides who is primary. **(agreed)** The rules below are the log
rules of the Raft protocol, with the vote replaced by the lookup service's choice.
**(agreed)** I have kept to them closely because they are well proven and easy to get
subtly wrong.

### What starts a new epoch

| Trigger | Noticed by |
| --- | --- |
| The primary has not sent a heartbeat for `heartbeat_timeout` | the lookup service |
| The primary registers again after a restart | the lookup service, from its registration |
| The partition has just been created | the lookup service |

A server is primary only in memory. After a restart it holds no role until it is
appointed again, under a new epoch.

### Steps

1. **New epoch.** The lookup service takes the partition's next epoch and journals it.
   If a member reports a promise at or above that epoch, it starts again above the
   reported one, so an epoch is not reused even if the lookup journal lost a record.
2. **Promise.** It sends `Promise(epoch)` to every member. A member records the epoch as
   its promise, stops being primary if it was, and replies with the epoch of its last
   entry and its log's length. From then on it refuses an `Append` from any earlier
   epoch.
3. **Choose.** Once every member has replied, or `retry_interval` has passed with a
   majority, the lookup service picks the member whose log is the most advanced:
   the highest epoch in its last entry, then the longest. On a tie it keeps the previous
   primary, then takes the lowest address. It journals the appointment. (Since then,
   the member that is primary for the fewest partitions comes before the lowest
   address: `docs/load-findings-plan.md`, section 2.)
4. **Appoint.** It sends `Appoint(epoch, primary, members)` to every member, again every
   `retry_interval` until each has answered.
5. **Take over.** The new primary appends a no-op entry in the new epoch, starts the
   worker and begins sending `Append`. It answers `GetHead` and `Commit` with `NotReady`
   until the no-op entry is committed.

With fewer than a majority replying, the partition has no primary and step 2 is sent
again until enough members are back.

### Why this loses nothing

- A committed entry is held by a majority of the members. The members that reply to
  `Promise` are also a majority. So at least one of them holds the entry, and the most
  advanced log among them holds it too.
- A member that has promised refuses the old primary. So the old primary cannot commit
  anything after the new one was chosen.

### Why the no-op entry is needed

Comparing logs by "epoch of the last entry, then length" has one trap. Suppose a
primary sends an entry to a minority and fails. Another server becomes primary, adds a
different entry at the same index, and fails before sending it. The first server is
appointed again and now gets its old entry onto a majority. It would be wrong to call
that entry committed: if the first server fails once more, the second can still be
chosen, because its last entry has a later epoch, and it would overwrite the old entry.

The rule that an entry counts only once an entry of the current epoch is committed
closes this. The no-op entry gives a new primary such an entry at once, so it does not
have to wait for a client's commit before it can report the head.

### Members that return

- **A replica that was down.** The primary's next `Append` reaches it. It removes any
  entries the primary does not have and receives the ones it lacks.
- **A primary that was replaced while it was cut off.** Its next `Append` is answered
  `Stale`, or it receives `Promise` or `Appoint`, and it stops. Entries it added and
  never committed are removed when the new primary's `Append` arrives.
- **A member that registers with the lookup service** is sent the current `Appoint` for
  each of its partitions.

## 10. Lookup service additions

### State

- for each partition server: when it was last heard from
- for each partition: its id, name, type, caps, members, epoch and primary

### Messages it handles

| Message | From | Reply |
| --- | --- | --- |
| `CreatePartition(name, type, caps)` | client | `PartitionCreated(partition_id)`, `PartitionExists` or `NoServers` |
| `LocatePartition(name)` | client | `PartitionLocated(partition_id, type, caps, epoch, primary, members)` or `NotFound` |
| `RegisterPartitionServer(for each partition held: id, promise, last entry's epoch, length, whether it is primary)` | partition server | `PartitionServerRegistered`, then `Appoint` for each of its partitions |
| `Heartbeat` | partition server | none, or `Reregister` if the server is unknown |
| `Promised`, `Appointed` | partition server | none |

- `CreatePartition` picks `partition_replication` members (default 3) in rotation from
  the partition servers that are alive, journals the partition and starts its first
  epoch. With too few alive it replies `NoServers`. Creating a partition that exists
  with the same type and caps replies `PartitionCreated` again. With different ones it
  replies `PartitionExists`.
- `PartitionLocated` has no primary while an epoch is being decided. The client asks
  again.
- `Heartbeat` and `Reregister` are the existing messages. The lookup service already
  answers a heartbeat from a server it does not know with `Reregister`, and each kind of
  server then sends its own registration.

### Journal

Three new records: `PartitionCreated(id, name, type, caps, members)`,
`EpochStarted(id, epoch)` and `PrimaryAppointed(id, epoch, primary)`.

If the lookup service restarts and the last epoch of a partition has no appointment,
it starts another epoch. An epoch is never used twice.

## 11. The client

`PartitionClient<E: Endpoint>` runs on the caller's thread and blocks, like
`ClusterBlockStore`. It has its own endpoint, separate from the block client's.

```rust
pub struct Head { pub index: u64, pub root: Option<BlockKey> }

impl<E: Endpoint> PartitionClient<E> {
    pub fn create(&mut self, name: &str, kind: &str, caps: TreeCaps) -> Result<(), PartitionError>;
    pub fn open(&mut self, name: &str) -> Result<PartitionInfo, PartitionError>;   // id, kind, caps
    pub fn head(&mut self, name: &str) -> Result<Head, PartitionError>;
    pub fn entry(&mut self, name: &str, index: u64) -> Result<Head, PartitionError>;
    pub fn commit(&mut self, name: &str, base: Head, root: Option<BlockKey>) -> Result<Head, CommitError>;
    pub fn resume(&mut self, pending: PendingCommit) -> Result<Head, CommitError>;
}
```

A transaction, from the application's side:

```
head = partitions.head("users-db")
tree = BTree::open(store, head.root, config from the partition's caps)
... read and edit the tree, including the write set if the type has one ...
root = tree.flush()
new_head = partitions.commit("users-db", head, root)
tree.reopen(new_head.root)       // it may be a merged root, not the one sent
```

What `commit` does:

- It sends `Commit` to the primary, and again every `request_timeout`.
- On `NotPrimary`, or no answer after a few sends, it asks the lookup service where the
  primary is now, and sends the same commit with the new epoch.
- (Since then, a commit starts from the primary the client last found, and gives up a
  silent one from that cache after one `request_timeout`: `docs/load-findings-plan.md`,
  section 3.)
- On `Busy` or `Unavailable` it waits and sends the same commit again.
- On `Committed` it returns the new head.
- On any other rejection it returns the reason and the current head. The client's
  changes are lost **(decided)**, and it starts again from that head.
- After `commit_timeout` with no answer it returns `InDoubt(PendingCommit)`. The commit
  may or may not have been added. `resume` sends the same commit again and gets the true
  answer.

A proposal that equals the base's root is answered at once with the base. Nothing is
sent.

## 12. Simulator threads

**(agreed: teach the simulator to host blocking threads.)** Today `SimNetwork` runs
everything on the calling thread, and services run inside whichever client is waiting in
`recv`. A worker is a blocking loop on its own thread, so it cannot run there as it is.

The change: the simulator can host real threads, and **exactly one of them runs at a
time**. That keeps a run decided by its seed alone.

- **State.** The network's state moves from `Rc<RefCell<_>>` to a mutex with a
  condition variable. `SimEndpoint` becomes `Send`. Services must be `Send`, which
  `LocalNetwork` already requires.
- **Hosted threads.** `start_thread(body)` creates a thread that waits until it is
  given the turn. The test's own thread is the first one to hold it.
- **Handing over.** The turn changes hands only inside `recv` and `run_for`. A thread
  that waits records its deadline and then steps the simulation, as now: frames and
  ticks in time order. After each step, if a waiting thread has a frame or has reached
  its deadline, the turn goes to it. With several ready, the one with the earliest event
  goes first, then the lowest address.
- **Time.** The clock moves only when the simulation steps. Work a thread does between
  two waits takes no simulated time.
- **Stopping.** `stop_thread(id)` closes the thread's endpoints. Its `recv` then returns
  at once, the block client gives up with `Unavailable`, and the worker sees
  `is_closed` and returns. A thread cannot be killed in the middle of a merge, so this
  is the only way to model a server that stops.
- **Stopping from a test.** `stop_thread` hands the turn to the thread and waits until
  it has finished, so a stop is complete before the test continues.
- **Starting and stopping from a service.** A service runs inside a step, on whichever
  thread is stepping, which can be the worker's own. So a `WorkerHost` call made by a
  service is queued and carried out when the step ends, and never waits. A stopped
  thread finishes the next time it is given the turn.
- **Panics.** A panic in a hosted thread is caught, the turn is handed back, and the
  panic is raised again on the test's thread. A worker bug therefore fails the test and
  does not hang it.
- **End of a test.** `shutdown()` stops every hosted thread. `SimCluster` calls it when
  it is dropped.

A test that starts no hosted thread must run exactly as it does today, frame for frame,
so that existing seeds keep their meaning.

This step changes `src/transport/sim.rs`, which every cluster test depends on. It
should start only after the current fix sweep is finished.

## 13. Failures

| What fails | What happens |
| --- | --- |
| A `Commit` or its reply is lost | The client sends it again. The `commit_id` finds the entry if it was added, so it is never added twice. |
| A `Commit` frame is duplicated | The second copy is ignored while the first is queued, and answered from the log or the table afterwards. |
| The primary stops before the entry reaches a majority | The entry may or may not survive the change of primary. The client sends the commit again to the new primary, which finds it or evaluates it afresh. |
| The primary stops after the entry is committed, before replying | The new primary has the entry. The client's resend is answered `Committed`. |
| The primary is cut off from the replicas but not from the lookup service | Commits wait and clients end `InDoubt`. Nothing is lost. Stepping down in this case is section 18. |
| An old primary keeps running after it was replaced | The members have promised the new epoch and answer it `Stale`. It can commit nothing. |
| A replica stops | Commits continue while a majority is up. The replica is brought up to date when it returns. |
| Fewer than a majority of members are up | The partition accepts no commits until enough return. |
| The worker cannot reach the block servers | It answers `Failed`. The client sees `Unavailable` and sends the commit again. |
| The worker panics or hangs | The log service stops it after twice `evaluate_timeout`, starts another and rejects the commit as `Unavailable`. |
| The lookup service stops | Partitions with a primary carry on. No primary can be replaced and no partition created until it is back. |
| A member's file is torn at the end | It cuts the file at the last whole record. It can only have lost entries it had not acknowledged, provided `sync_log` is on. |
| A member loses its whole directory | Not handled. It would come back having forgotten entries it acknowledged, which can lose a committed entry. Section 18. |
| A client stops between flush and commit | Its blocks are orphans. |

## 14. Configuration

```rust
pub struct TreeCaps {
    pub max_leaf_size: u32,
    pub max_branch_entries: u16,
    pub max_root_entries: u16,
}

pub struct PartitionServerConfig {
    pub heartbeat_interval: Duration, // default 1 second
    pub retry_interval: Duration,     // default 1 second
    pub sync_log: bool,               // default true
    pub max_base_age: Duration,       // default 1 hour
    pub max_queue: usize,             // default 64 commits per partition
    pub evaluate_timeout: Duration,   // default 30 seconds
    pub append_batch: usize,          // default 1024 entries per Append
    pub worker_memory_budget: usize,  // default 64 MiB, the worker tree's budget
    pub worker_cache_budget: usize,   // default 16 MiB, the worker's block cache
}

pub struct PartitionClientConfig {
    pub request_timeout: Duration,    // default 5 seconds
    pub commit_timeout: Duration,     // default 60 seconds
}

// LookupConfig gains:
//     pub partition_replication: usize,   // default 3
```

Tests use tiny values: an `append_batch` of 2 and a `max_base_age` of a few simulated
seconds. Catching up in pieces and `BaseTooOld` then both happen within a few commits.

## 15. Files

| File | Contents |
| --- | --- |
| `src/partition.rs` | The log service: message handling, roles, the commit queue and config |
| `src/partition/log.rs` | A member's log file and replay |
| `src/partition/replicate.rs` | `Append` on both sides, promises, and when an entry is committed |
| `src/partition/worker.rs` | `WorkerHost`, the worker loop, `Evaluate` and `Verdict` |
| `src/partition/merge.rs` | The `MergeFunction` trait, the registry, `HeadOnly` and `records` |
| `src/partition/client.rs` | `PartitionClient` |
| `src/lookup/partitions.rs` | The partition table, creation, epochs and appointments |
| `src/lookup/journal.rs` | The three new records |
| `src/wire/message.rs` | The new messages |
| `src/btree.rs`, `src/btree/edit.rs` | `Snapshot::at`, `reopen` and `clone_record` |
| `src/btree/locate.rs` | `same_record_at` |
| `src/btree/flush.rs` | Leaving grafted entries alone |
| `src/transport/sim.rs` | Hosted threads |
| `src/transport/local.rs` | A `WorkerHost` on real threads |
| `src/test_support.rs` | `SimCluster` gains partition servers |
| `src/partition_tests.rs` | The protocol tests and the model test |
| `src/lib.rs` | The new modules |

## 16. Tests

**Simulator threads.** A hosted thread exchanges pings with a service. The same seed
gives the same run with several hosted threads. A thread stopped while waiting returns.
A panic in a hosted thread fails the test. The existing simulator tests pass unchanged,
with the same frame counts.

**`clone_record`.** Added to the B-tree model test as a new step: clone a random record
from a random earlier snapshot, checked against the model. Targeted cases:

- a record absent from the source is removed
- a record with holes
- a record of many leaves under a tiny memory budget
- the first and the last record of a tree
- a clone followed by an edit of the same record, and the reverse
- a count of store calls showing that no leaf is written and no leaf is read
- a read failure at every point, with the failure-injection store

**`same_record_at`.** Added to the B-tree model test: for random pairs of snapshots and
random keys, a true answer must mean the model's bytes are equal. Targeted cases:

- a record untouched across many flushes that edited its neighbours is the same
- a record edited and then edited back is reported as changed
- a record absent from both, and from one
- a record cloned with `clone_record` is the same as its source
- a count of store calls showing that no leaf is read, and that a shared subtree is
  skipped

**Log file.** Replay gives back the same entries and promise. A file cut at every
byte offset recovers to its last whole record. A `Truncate` record is honoured.

**Commit protocol**, driven on `SimNetwork`:

- an accepted commit, and a stale one rejected by `HeadOnly`
- your example with `records`: A changes `Users`, B changes `Notes`, both from the same
  head. B's commit is merged, the head holds both, and the worker wrote no leaf
- two clients changing the same record: the second is rejected with that key
- a `records` commit that declares a system key is rejected
- a `Commit` sent twice, and one sent again after its reply was dropped: one entry, the
  same answer
- a duplicate of a rejected commit arriving late is not evaluated again
- `UnknownBase` and `Busy`
- `BaseTooOld`: a base passed long ago is rejected, a base passed by many commits in a
  short time is not, and an old head that nothing has passed is not
- after a change of primary, a base from before it is accepted until `max_base_age`
  has passed since the takeover
- a worker that cannot reach the block servers: `Unavailable`, then success on resend

**Replication and failover**, driven message by message:

- an entry is committed with one replica down, and not with two down
- a replica that returns with a stale tail removes it and catches up, in pieces
- the primary stopping before the entry is sent, after a minority holds it, after a
  majority holds it, and after it is committed but before the reply
- a replaced primary that keeps running commits nothing
- the case in "Why the no-op entry is needed", step by step: the old entry is not reported
  as committed until the no-op entry is
- the lookup service restarting after each step of an appointment

**Model test with faults.** Several clients, some on hosted threads so that their
transactions truly interleave. Each repeats: read the head, edit random records, flush,
commit. The network drops, delays, duplicates and reorders frames, and partition
servers, block servers and the lookup service stop and restart. The checks after every
round:

- every commit that was answered `Committed` is in the log exactly once
- no answered commit is lost by a change of primary
- the head's tree equals the model with the log's commits applied in order
- nothing from a rejected commit is in the head
- a commit that ended `InDoubt` is either wholly in the head or wholly absent
- for `records`, each entry's write set matches the difference between its tree and
  the tree before it: since the append plan, an appended record's `from` is its length
  in the entry before

**Threads.** One end-to-end test on `LocalNetwork`: a lookup service, block servers,
three partition servers and several clients committing at once.

## 17. Build order

Each step ends with `cargo test`, `cargo clippy --all-targets -- -D warnings` and
`cargo fmt --check` passing.

1. **Simulator threads.** After the fix sweep.
2. **B-tree.** `Snapshot::at`, `reopen`, `clone_record` and `same_record_at`, with their
   tests.
3. **Wire and lookup.** The messages, partition servers registering, `CreatePartition`
   and `LocatePartition`. One member per partition and no failover yet.
4. **Partition server with one member.** The log file, `GetHead`, `GetEntry`,
   `Commit`, the worker, `HeadOnly` and `PartitionClient`. At the end of this step two
   clients can share a database.
5. **Merging.** Write sets and the `records` type.
6. **Replication.** `Append`, the majority rule and catching up a replica that returns.
7. **Failover.** Epochs, `Promise`, `Appoint` and the no-op entry. The model test with
   faults starts here.
8. **Tidy-up.** Update the Architecture section of `AGENTS.md`.

## 18. Later

Not part of this plan:

- **The fast path.** Adding a proposal without running the function when the base is the
  head, for types that say this is safe.
- **Cloning a range of a record, `clone_range`** (section 7).
- **`same_record_at` over a range of keys**, and a walk that lists the records that
  differ between two trees.
- **Replacing a member that is gone for good, and a member that lost its directory.**
  Changing the members safely needs a period in which both the old and the new set must
  agree, or a committed entry can be lost.
- **A primary that steps down** when it can reach the lookup service but not a majority.
- **A highly available lookup service.**
- **Reads from replicas, and telling clients about a new head.** Clients ask the primary
  for now.
- **Reclaiming space.** The commit log defines which roots are kept. Blocks have to be
  found by walking from those roots, because `clone_record` shares leaves between trees
  that different clients wrote. Trees that clients are still building must be spared,
  which `max_base_age` makes possible once entries carry a real time. Rejected and
  merged commits both leave orphans.
- **Shortening the commit log**, in the file and in memory. **This has to be settled
  before production use.** Every commit adds 41 bytes to each member's memory and file,
  for ever, so a long-running system grows without bound. The likely shape is a recent tail
  in memory with older entries read from the file, and then cutting the file once
  reclaiming space defines which roots are kept.
- **Checking declared changes in the service**, by comparing the trees.
- **Isolation.** Checking only what each side wrote lets two commits pass when each read
  what the other wrote. Stopping that needs read sets, including ranges, and is a choice
  for each type.
- **SQL-style and filesystem-style functions.** **(decided: not in the first version)**
- **Commits that span partitions.** These need a two-phase commit between primaries.
- **Pipelined commits: evaluating the next commit before the last is committed, and
  committing several in one entry.** One primary per partition is the limit on commit
  rate. The next commit would be evaluated against the last entry appended, not the
  last committed. That is sound under Raft's log rules (section 9), because an entry
  commits only if every entry before it does, but it changes the decided rule that one
  commit is evaluated at a time, each after the one before is committed.
  `docs/service-throughput-plan.md`, section 12, explains it.
- **Spreading primaries, and commits that use the cached location.** New partitions
  held by the same members all got the lowest address as primary, and every commit
  located its partition first. Both are now built, as `docs/load-findings-plan.md`
  plans them (sections 2 and 3, and its Implementation notes).

## Assumptions to confirm

Your answers:

- **1, Raft's log rules with the lookup service choosing the primary:** accepted.
- **2, members fixed at creation:** accepted.
- **17, "impossible to block" means bounded waits:** accepted.
- **18 and 19, the log keeps every entry, old entries are readable, and partitions
  are created and found through the lookup service:** accepted.
- **5, the write set's key:** changed. A range of system keys is reserved, the top
  65,536, and the write set is one of them. Section 6 now says so.
- **7, an unknown type gets `HeadOnly`:** accepted.
- **13, declared changes are trusted:** accepted.
- **8, the limit on a base:** changed. It is an age, not a count of entries, and the
  default is 1 hour. Section 4 now says so.
- **The function compares the base with the head, and reads no entries in between:**
  your correction. Sections 5, 6 and 7 now say so, and `same_record_at` was added for
  it.
- **14, the whole log in memory and a file that is never shortened:** accepted for
  the first version only. It grows without bound, so it must be settled before
  production. Section 18 says so.
- **The name "partition":** kept. It is the unit of consistency, used whole for strict
  rules or as one of many shards. Section 1 now says so.
- **Names you chose:** "merge function" (was consensus function), with the trait
  `MergeFunction` and the file `merge.rs`; `clone_record` (was `copy_data`); "write set"
  (was change record), at `WRITE_SET`; and "commit log" (was journal), with `log.rs`
  and `sync_log`; and "no-op entry" (was marker entry), the Raft term. "Lookup service"
  is kept.
- **3, 4, 6, 9 to 12, 15 and 16:** accepted as written.

Every assumption now has an answer.

1. **Failover follows Raft's log rules**, with the lookup service choosing the primary
   (section 9). The visible cost is the no-op entries in the log. The alternative I
   considered compares logs by the last epoch in which a member was in step with a
   primary. It needs no such entries, but its rules for cutting back a log are harder
   to get right.
2. **Members are fixed at creation** (section 18). A partition created with 3 members
   survives one of them being down, for as long as it takes to come back.
3. **A commit carries the epoch, and a server is primary only in memory** (section 4).
   Together they stop a late duplicate of a rejected commit from being accepted by a new
   primary.
4. **Three outcomes: accept, merge, reject**, and the function is given a tree open at
   the head (section 6). `Accept` is legal only when the base is the head.
5. **The write set is a convention**, at `RecordKey(u128::MAX)`, and the partition
   service never reads it (section 6). The top 65,536 keys are reserved as system keys
   in every partition, and that key is the last of them.
6. **The `records` type ships in the library** as the first merging function. The
   alternative is to keep it in the tests.
7. **An unknown type gets `HeadOnly`.** The alternative is to refuse to become primary
   for it.
8. **`max_base_age` is a time, 1 hour by default** (section 4). A base is too old
   once it has been out of date for longer than that, however many commits have passed
   it. A repeated `commit_id` is found however old it is.
9. **The tree's caps are partition metadata**, fixed at creation.
10. **A commit that times out is `InDoubt`**, and `resume` settles it.
11. **Commits are evaluated strictly one at a time**, each waiting for the one before to
    be committed.
12. **A worker has two addresses, picked by the host**, and a partition client has its
    own endpoint.
13. **The function's word on declared changes is trusted** in the first version.
14. **A member holds its whole log in memory**, at 41 bytes an entry, and the file
    is never shortened.
15. **`Heartbeat` and `Reregister` are shared** with the block servers.
16. **Names**: module `partition`, the types `PartitionClient`, `MergeFunction`,
    `HeadOnly` and `WorkerHost`, and the type string `records`.
17. **"Impossible to block" means bounded waits.** Nothing else in the partition server
    can hold a worker up, and a worker holds nothing else up. Its own block reads and
    writes can still be slow, so each job has `evaluate_timeout` and ends in a rejection
    the client can retry (section 5). Say so if you meant something stronger.
18. **The log keeps every entry, and old entries can be read by index** (section 3).
    I proposed both in discussion and you did not answer them directly.
19. **Partitions are found and created through the lookup service** (section 10), with
    an explicit `CreatePartition(name, type, caps)`. Also proposed and not answered.

## Implementation notes

Every step of section 17 is built, in that order, with the tests of section 16. Step 4
was written in the replicated shape from the start (an epoch, the no-op entry, and
"committed when a majority of the members hold it" with one member), so steps 6 and 7
only extended it. Step 1 was meant to wait for a fix sweep; the tree was clean, so it
went first. Where the code differs from the plan or adds to it:

### Simulator threads (step 1)

1. **The baseline is pinned.** Before `sim.rs` changed, two ping runs and one
   `SimCluster` run were recorded as constants (`runs_match_the_recorded_baseline`,
   `a_cluster_run_matches_the_recorded_baseline`). They still match, frame for frame.
2. **Picking the next thread.** Ready threads are ordered by the time of their event
   (the arrival of their oldest frame, or their deadline), then by the address they
   wait on, then by the order they started. The test's thread in `run_for` waits on no
   address and counts as address 0. A deadline is reached only once nothing in the
   simulation is due at or before it, as `recv` always behaved.
3. **Closed endpoints.** A stopped thread's endpoints lose the frames sent to them, and
   `send` from one does nothing. `recv` on one returns at once, and no time passes.
   To a stopped thread every endpoint acts closed, not only its own two, so a wait on
   any endpoint ends at once (found in review: a wait on another endpoint ran to its
   deadline). A thread may stop itself: `stop_thread` then only closes, and the
   thread finishes when its body returns. `run_for` from a stopped thread returns at
   once and does not move the clock.
4. **Addresses.** Hosted threads get addresses from 2^32 up, two at a time, far from
   the ones tests choose. `SimHost` (the simulator's `WorkerHost`) holds the network
   weakly, so a service does not keep it alive. `shutdown` during a panic only closes
   endpoints, since waiting could raise a second panic. A thread that finishes hands
   the turn on, which can step the simulation and so run services: a panic there is
   caught too and raised on the test's thread.

### B-tree (step 2)

5. **`Snapshot::root()`** gives a version's root back, and `RecordKey::from_u128` is a
   `const fn`, so `WRITE_SET` is a constant. `BTreeConfig::validate` is public, so a
   client can check caps before creating a partition.
6. **`clone_record`** reads every source entry first, so a failure before the first run
   leaves the working tree as it was. The runs hold a quarter of the memory budget's
   worth of entries (40 bytes each). They go in through a new splice content,
   `Insert::Entries`, which never loads or joins a leaf: it always lands on a boundary
   between entries, since the record's old range is removed first.
7. **`same_record_at` counts neighbouring holes of a record as one.** Pooling in a flush
   can bring together two holes that sat in different bottom branches, and they are
   then merged. That changes the entries but not the bytes, and without this an
   untouched record would look changed. The model test checks, at every flush, that
   every record not edited since the last flush is the same in both versions.

### Wire and lookup (step 3)

8. **Names.** The plan's rejection reasons are `CommitRejection` on the wire, since
   `RejectReason` already names the block servers' refusals. A worker's answer is an
   `Outcome`. Both, and the other partition values, are in `wire/partition.rs`. Names
   and types are a `u8` length and UTF-8 bytes, checked on decode, as are the 1 KiB
   limit on a conflict's detail and the place of each entry in an `Append`.
9. **`Promise` and `Appoint` carry the partition's metadata** (name, type, caps), so a
   member that does not hold the partition yet creates its log from either.
10. **`Promised` carries the member's own promise, and whether the request got its
    vote.** Section 9, step 1 starts again above a reported promise "at or above" the
    epoch, but a member answering a resent `Promise` has promised the epoch too. So a
    member votes at most once in each epoch, kept as a `Vote` record in its log, and an
    answer counts only if it is the member's vote. A member that voted in the epoch
    already may have voted in an election the lookup journal lost, and the lookup
    service starts again above it, as it does above a later promise. Two elections in
    one epoch therefore cannot each count a majority. A promise learned from `Append`,
    `Stale` or `Appoint` is not a vote, so a replaced primary that hears of the new
    epoch from a replica before its own `Promise` arrives can still be chosen in it.
    An answer that is lost and answered again after a resend costs an epoch, and so
    does a duplicated `Promise` whose second answer arrives first.
11. **Replies to clients carry no partition id**: a reply is matched by its request
    id. `Appoint` and `Append` go out with the epoch as their request id, and `Promise`
    with a stamp new for each election. The lookup service counts only answers that
    echo the current election's stamp, so an answer to an earlier run's `Promise`,
    delivered late, is not counted. Like the block services' stamps, these rely on the
    clock moving forward between runs of the lookup service.
12. **Partition servers are kept apart from block servers.** The lookup service places
    blocks only on block servers and partitions only on partition servers. A
    `Heartbeat` is looked up in both tables before it is answered `Reregister`.

### Partition server (steps 4 to 7)

13. **`PartitionServer::open` takes the server's own address**, since `Appoint` names
    the primary by address.
14. **`Appended(length)` is the length known to match the primary's log**: the index
    before the `Append`'s first entry, plus its entries. A replica's whole length can
    include a stale tail that an empty `Append` did not reach, and counting it would
    commit entries the replica does not hold. This is Raft's match index.
15. **A server is primary only in an epoch first promised in this run**: one above the
    promise its log held when the server started, however it learned of the epoch
    (`Promise`, `Append`, `Stale` or `Appoint`). If a late `Appoint` names it primary in
    an epoch promised before it restarted, it does not take it, and registers again
    instead. Its registration says it is not primary, so the lookup service starts a
    new epoch. This holds section 9's rule that a server that restarts is never primary
    again on its old epoch, against frames still in flight.
16. **The age of a base** runs from the first entry after it with *another root*. That
    matches "the base is the head means the same root": a commit whose merged tree is
    the head's does not age a base.
17. **`Busy`** counts the commits waiting in the queue, not the one being evaluated. A
    repeated `Commit` that finds its commit waiting moves the answer to the newest
    request, so the client hears it whichever copy it last sent.
18. **`GetEntry`** is answered by the primary only, like `GetHead`. A log file is
    created under a temporary name (`.tmp`) and renamed once its first record is
    written and synced, whether or not the log syncs. At startup, a temporary file
    whose first record is not whole belongs to a partition that was being created
    when the server stopped, which it never answered for: the server deletes it. One
    whose first record is whole lost its rename in a crash, and is renamed into place.
    A log file whose first record is not whole is damaged, and the server refuses to
    start rather than drop it, since the member may have voted or acknowledged
    entries (section 13). The directory is never synced, so a crash can still lose a
    new file under either name, as it can the block servers' files.
19. **`PartitionServerConfig` gains `worker_request_timeout`**, the timeout of the
    worker's block client (default 5 seconds).
20. **`WorkerHost` addresses.** A worker's second address is its first plus one.
    `LocalHost` gives out addresses from 2^32 up, from a counter its clones share.
21. **The `records` type accepts a proposal built on the head** (after checking its
    write set for system keys), so such a commit costs no merge. A write set that does
    not decode is a conflict with no detail.

### Client

22. **`PartitionClient::next_commit_id`** returns the id the next commit will carry, so
    an application can note what a commit changes before sending it. The model test
    relies on it. `PendingCommit` shows its `commit_id` and `root`.
23. **`PartitionError` has `InvalidName` and `InvalidCaps`**, and `create` checks both
    before sending anything. `head` and `entry` give up after `commit_timeout`.

### Tests

24. **The by-hand tests** (`partition_tests/by_hand.rs`) run a real lookup service and
    real partition servers, with every message in one queue that the test delivers or
    loses. Their workers are played by the harness, which answers as `HeadOnly` would
    or, for the hung-worker case, not at all.
25. **The model test with faults** uses four block servers, so that one can stop while
    new blocks still find three, three partition servers, two clients on hosted threads
    and one on the test's thread. A partition server stops in the middle of a round,
    often the primary, and the clients' commit timeout is short (800 ms), so commits do
    end in doubt and are resumed. A client resumes a commit in doubt before its next
    commit only half the time (always once two are in doubt), and picks one at random,
    so earlier commits are resumed after later ones and some are `Superseded`. After
    each round the primary's log file is read, each new entry's tree is checked
    against the one before it and its write set, and each client's commits must
    appear in the order it made them.

### After the review

26. **A commit below a client's latest answer is `Superseded`.** Section 4, rule 3
    ignored it, so `resume` on a commit that was not added, once a later commit of
    the client had been answered, ended in doubt every time, though section 11
    promises the true answer. Now the primary rejects it as `Superseded` (not
    retryable): it is not in the log (rule 2), and rule 3 keeps it from being
    evaluated. Unless it is still waiting: a later commit rejected before it reaches
    the queue (`UnknownBase`, `BaseTooOld`) is answered while an earlier one is queued,
    evaluated or appended, and that earlier one then gets rule 4's treatment. The
    later commit need not have an answer yet: a commit below one of its client that
    this primary has queued is superseded too, since it would be added after it. That
    holds once the later one is dropped without a final answer (`Unavailable`). The
    table keeps only the latest answer, so an earlier commit that was rejected for
    another reason (`Stale`, say) and is resumed later reports `Superseded`, not its
    first reason. The table of answers is in memory only, so every committed entry also
    counts as its commit's answer, including entries an earlier primary added. A new
    primary therefore knows each client's latest commit in the log, and a copy of an
    earlier one reaching it is not evaluated. Before, it could be added after the
    later commit.

    One case stays open. A rejection is not in the log, so if a client's latest
    answer was a rejection, a new primary does not know of it. An earlier commit of
    that client that was not added, reaching the new primary, is evaluated and can be
    added by a `resume`. That is a true answer ("added now"). It contradicts an
    earlier `Superseded` answer only if the application resumes a commit it was told
    was superseded. A copy sent before that answer cannot do it: one with the old
    epoch is answered `NotPrimary`, and one with the new epoch comes only from a
    `resume` that has moved to the new primary, which no longer takes the old one's
    answer (note 27). Closing the case needs rejections in the replicated log.
27. **`resume` takes answers only from the primary it asks now.** It used to accept an
    answer to any request it had sent, so an earlier primary's late `BaseTooOld` could
    arrive after the new primary (whose base ages start again at its takeover) had
    added the commit, and the client reported a rejection for an entry in the log.
    When the primary or the epoch it asks changes, earlier requests no longer count.
    Ignoring a late `Committed` from an earlier primary loses no answer: the entry is
    in the new primary's log, which answers it under rule 2.

### After the append plan

The append plan (`docs/append-plan.md`, built on 19 November 2026) changed the `records`
type in place, as its assumption 1 agreed: the write set gained a kind for each record
(section 6 above now says so), and `Records::evaluate` merges explicit appends and
compactions as well as records the head did not change. `encode_write_set`,
`decode_write_set` and `write_write_set` take `(RecordKey, Change)` pairs. The model test
of section 16 now also appends, and expects each appended record's `from` to be its
length in the entry before.
