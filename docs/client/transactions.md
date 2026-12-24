# Client guide: the transaction pipeline

This document describes what happens to a transaction between `begin` and the response
to `commit`, what each outcome means, and how the caller should handle it. Read
[`introduction.md`](introduction.md) first. The merge function, which makes the decision
in the middle of the pipeline, is described separately in
[`merge-functions.md`](merge-functions.md).

## 1. The stages

```
 client                                   partition's primary            its merge worker
 ------                                   -------------------            ----------------
 begin      read the head  ------------>  answers (index, root)
 edit       in memory only
 commit     write the model's metadata
            flush: new blocks stored
            Commit(base, new root) ---->  checks the request
                                          queues it
                                          Evaluate(base, head, root) --> merge function:
                                                                         accept, merge
                                          <-----------------  Verdict    or reject
                                          appends an entry to the log,
                                          sends it to the replicas
                                          a majority hold it: committed
            new head  <-----------------  Committed(index, root)
```

The key point: **the client builds the entire new version first, and the partition only
decides whether the root of that version is added to the log.** Until that decision, the
new blocks are stored but nothing references them, so no other client can see them.

## 2. Begin

`named::begin` checks that the partition is of type `named`, asks the partition's
primary for the current head, and opens a tree at the head's root. That head becomes the
transaction's *base* (returned by `base()`).

- **Consistent reads.** The transaction reads the base version plus its own edits.
  Commits that other clients make after `begin` are not visible, so every read within one
  transaction sees the same version.
- **Client set.** The transaction takes a set of service clients (a partition client and
  a block client) from the pool, and holds that set until the transaction ends.

## 3. Edit

Edits modify a tree in the transaction's memory. Nothing is sent to the partition, and
dropping the transaction discards all of its edits.

Under the handle, the tree transaction records each record it edits, together with the
kind of edit. This record of edits is the transaction's *edit log*, and it is held in
memory only. At commit, `named` converts the edit log into its *write set*, which the
merge function reads:

| Edit | Recorded in the edit log as | Recorded in the write set as |
| --- | --- | --- |
| `append`, `RecordMut::append`, writes to an `Appender` | `Appended` | `Appended` |
| `compact` (only when it changed something) | `Compacted` | `Compacted` |
| Every other edit: `put`, `remove`, `insert`, `delete`, `overwrite`, `Write` on a `RecordMut`, and the `RecordMut` methods `insert`, `delete`, `insert_zeros` and `truncate` | `Changed` | `Replaced` |
| Two different kinds of edit on the same record in one transaction | `Changed` | `Replaced` |
| An edit of zero bytes, removing a record that does not exist, and any read | Not recorded | Not recorded |

- **Failed edits are still recorded**, because a failed edit may have changed part of
  the record. (The kind is decided before the edit runs.)
- **The kind matters when another client commits first.** A record recorded as appended
  can still merge with another commit's change to the same record; a record recorded as
  replaced cannot ([`merge-functions.md`](merge-functions.md), section 3).
- **Writing at the end of a record is not automatically an append.** A write at the
  record's end that does not use one of the explicit append calls above counts as
  `Replaced`.

Name operations are recorded in a separate record, `named`'s *operation log*. Each call
to `create`, `delete_name` and `open` adds an entry to the operation log, and the merge
function replays those entries on the head. `delete_name` also adds the name's record to
the write set as `Replaced`, even if that record was empty.

## 4. Commit, on the client

`named::Tx::commit` performs the following steps, in this order:

1. **Interrupted name call.** If a name call failed part way, `commit` returns
   `named::Error::Interrupted` and sends nothing. (A name call refused with
   `named::Error::Exists` or `named::Error::Missing` does not count, because such a
   refusal edits nothing.)
2. **Metadata.** If the transaction has pending changes, `commit` writes `named`'s
   metadata into the tree:
   - the operation log, at the system key `named::LOG` (or, if nothing was logged,
     `commit` removes that record);
   - the write set, at `named::WRITE_SET`. It contains one change for each record the
     transaction edited, taken from the edit log, excluding the model's four metadata
     keys (`named::WRITE_SET`, `named::LOG`, `named::CATALOG` and `named::STAMP`). It
     also declares the key of each deleted name as `Replaced`, even if that record was
     empty;
   - the stamp, at `named::STAMP`: the index of the base. The merge refuses a commit
     without this stamp.
3. **Failed edit.** If any edit of the transaction failed, whether made through the
   transaction or through a record handle (including a handle that was dropped holding
   bytes it could not apply), `commit` returns the first such error and sends nothing.
   This is because an edit can fail part way and leave some of its changes applied. A
   refusal that changed nothing, such as an offset past the end of the record, also
   counts as a failed edit.
4. **Nothing pending.** If the transaction has no pending changes, `commit` returns the
   base and sends nothing. Committing a read-only transaction costs nothing.
5. **Flush.** `commit` flushes the tree, which stores the new blocks on the block
   servers. If the flush fails, `commit` returns `Error::Tree`, and the commit is never
   sent.
6. **Send.** `commit` sends a `Commit` message with the base and the new root to the
   primary, under a `commit_id` that identifies this commit and no other, and waits for
   the response.

`commit` takes the transaction by value. Whatever the response, the transaction is
finished.

## 5. What the primary does

### Checks on arrival

The primary checks each arriving commit in the following order. The first check that
applies determines the response:

| Check | Response |
| --- | --- |
| This server is not currently the partition's primary, or has not finished taking over as primary | The client locates the primary again and resends the commit. The caller does not see this. |
| The primary gave this commit a final rejection, and has not since answered or queued a later commit under the same client ID | The same rejection again, for as long as the primary remembers the client ID (see "Forgetting client IDs" below). |
| The commit is already waiting (queued, being evaluated, or being searched for in the log) | No immediate response. The response is sent when the commit's processing completes. |
| The log contains an entry with this `commit_id` after the commit's base | `Committed`, with that entry. This is what makes resending a commit safe. |
| The log contains an entry of a later commit under the same client ID after the base | Rejected: `Superseded` |
| The primary has answered or queued a later commit under the same client ID | Rejected: `Superseded` |
| The base is not an entry of this log | Rejected: `UnknownBase` |
| The commit's blocks were written for another group than the partition's | Rejected: `WrongGroup` |
| The commit references uncommitted data older than the protection window (24 hours by default) | Rejected: `Expired` |
| The base stopped being the head more than `max_base_age` ago (one hour by default) | Rejected: `BaseTooOld` |
| `max_queue` commits are already waiting (64 by default) | `Busy`. The client resends the commit. |
| None of the above | The commit is queued. |

### Searching the log

The primary searches the log from the commit's base to the head. A resent commit is
therefore found only if it is resent on the same base it was originally sent on.
`PartitionClient` and `resume` always resend a commit this way, because a
`PendingCommit` keeps its base. As a result, the commit's own entry, and the entry of any
later commit under the same client ID, always come after that base in the log.

A search over many entries (for example, for a transaction that was left open while a
million other commits were made) proceeds in steps of at most one million entries at a
time. That budget is shared by all of the partition's searches together, and the commit
waits while its search proceeds. While `max_queue` commits are waiting for their
searches, any further commit whose search would also have to wait is answered `Busy`,
and the client resends it.

### Forgetting client IDs

The primary forgets a client ID, along with any rejection it gave under that ID, once it
has not heard from that client for between one and two `max_base_age` periods (one to
two hours by default). A client ID with a commit still waiting is not forgotten. If a
copy of a rejected commit arrives after its client ID has been forgotten, the primary
processes it again from the start, as a new commit, and may add it. This is why rule 3
of section 8 says never to resend a rejected commit.

### Base age

- A base's age is the time since it stopped being the head: that is, since the first
  later entry with a different root was committed.
- A base that is still the head has no age, however long ago it was read. Neither does a
  base whose root is the same as the head's root. An idle partition therefore never
  rejects a transaction for being slow.
- A base's age may be computed as up to one thousandth of `max_base_age` too young (3.6
  seconds for one hour), but never too old.

### Dropped base versions

When a partition has a retention policy, older versions are eventually dropped ([`introduction.md`](introduction.md),
section 4). If a transaction's base version is dropped (and is not retained as a snapshot):

- Reads fail with `Error::Partition(PartitionError::Reclaimed)` as soon as they access reclaimed blocks.
- Committing is rejected with `BaseTooOld`, unless the head still shares the same root as the base.

If the base version is retained as a snapshot, the transaction can continue reading, though committing is still rejected.

Because a retention window cannot be shorter than `max_base_age`, any commit on a dropped base would already be too old. Read-only transactions can remain open longer, so callers should handle `Reclaimed` if retention is enabled.

### Age of uncommitted data

A transaction can flush blocks to storage well before committing—either under memory pressure or by adopting an upload. To distinguish in-flight work from orphaned blocks, the system protects uncommitted blocks for at least `ReclaimConfig::unfinished_for` (24 hours by default). A commit referencing blocks older than that window is rejected with `Expired`. Unless `ReclaimConfig::clear` is disabled, those blocks may also have been reclaimed; if the transaction tries to read back its own flushed edits after reclamation, the read fails with `Error::Partition(PartitionError::Reclaimed)` before commit. In either case, restart the transaction from the current head.

- Expiration is measured from the oldest block written by the transaction or its uploads, not from when the transaction began. A transaction that buffers all edits in memory until commit never expires.
- The primary checks expiration both when the commit arrives and again when its turn for evaluation comes.
- A commit already present in the log is always answered with `Committed`, regardless of age.
- When `ReclaimConfig::enabled` is `false`, nothing expires.

### Evaluation

Commits to one partition are evaluated one at a time, in the order they were queued. The
merge worker runs the partition type's merge function on three trees: the base, the
head, and the proposal (the client's new root). The function returns one of three
verdicts:

- **Accept**: use the client's root unchanged. This is possible only when the base is
  still the head.
- **Merge**: use a new tree, which the function built on top of the head from the
  client's changes. The worker stores this tree before responding.
- **Reject**, with a reason.

### The log

On accept or merge, the primary appends an entry with the next index and the root, and
sends the entry to the other servers that hold the partition. Once a majority of the
partition's servers hold the entry, it is committed: it becomes the new head, and the
client receives its response. The primary does not start on the next commit until then,
so the head that a merge function sees is always a committed entry.

On a rejection, nothing is added to the log. The blocks written by the client remain
unreferenced and are reclaimed once they are older than `ReclaimConfig::unfinished_for`.

## 6. Outcomes

| `commit` returns | Was the commit added? | What the caller should do |
| --- | --- | --- |
| `Ok(head)` | Yes, as entry `head.index`. | Continue from `head`. |
| `Err(Rejected { reason, head })` | No. The changes are lost. | Depends on the reason (see below). `head` is the head at the time of the rejection. |
| `Err(InDoubt(pending))` | Unknown. No response arrived within `commit_timeout` (60 seconds by default). | Call `Partition::resume(pending)`. **Never** make the changes again. See section 8. |
| `Err(Tree(_))` | No. Either an edit of the transaction failed (the error is that edit's error, or the first one's if several failed), or the flush failed. Nothing was sent. | Start again. The changes are lost. |
| `Err(Partition(_))` | No. The partition service could not be reached. | Start again later. The changes are lost. |

Rejection reasons:

| Reason | Meaning | What to do |
| --- | --- | --- |
| `Stale` | The partition type accepts only commits built on the head, and another client committed first. | Start again from the new head (section 7). |
| `Conflict(detail)` | The type's merge function refused the commit. For `named`, the detail is described below. | Start again from the new head (section 7). If the function refuses for a reason that another attempt cannot fix, stop instead. |
| `BaseTooOld` | The base has been out of date for longer than `max_base_age`. | Start again from the new head (section 7). |
| `Expired` | The transaction or an adopted upload wrote blocks older than the uncommitted-data protection window (24 hours by default). | Start again from the new head (section 7). If the expired blocks came from an upload, `adopt` will fail with `Error::UploadExpired`—upload the bytes again. |
| `UnknownBase` | The base is not in this partition's log. A base read from the head never causes this. | Treat it as a bug. Do not retry. |
| `WrongGroup` | The commit's data was written into the files of another group of partitions. A transaction of this API always writes for its own partition's group, so this reason should not occur through this API. | Treat it as a bug. Do not retry. |
| `Superseded` | The commit was not added, and a later commit under the same client ID has already been answered. This API retires a client ID as soon as one of its commits ends in doubt, so this reason should not occur through this API. | Treat the commit as not added, and do not resume it again. |

The detail of a `named` conflict is one of the following:

- **A record key**: the key of a record that both sides changed, as 16 bytes,
  little-endian.
- **A refused name**, encoded as `[kind u8][name]`, where kind is:
  - 0 for a `create` of a name that another commit created first;
  - 1 for a `delete_name` of a name that another commit deleted first;
  - 2 for an `open` of a name that another commit deleted first.
- **Empty**, for metadata that cannot be decoded or a catalog that cannot be read as a
  set of names. A transaction made through the handle does not cause this.

If a commit has both a refused name and a conflicting record, the refused name is
reported. The two forms can have the same length: a 15-byte name produces a 16-byte
detail, the same length as a key. A transaction that logged no name operations only ever
receives keys.

Two further rejection reasons exist: `Busy`, and `Unavailable` (the merge worker failed
or timed out). The client resends such a commit automatically, with the same
`commit_id`, so the caller never sees these reasons. If they persist until
`commit_timeout` expires, the result is `InDoubt`.

**When the result is `Ok`, the committed root may not be the root the transaction
built.** After a merge, it is a tree that also contains what other clients committed in
the meantime. Usually this makes no difference, but explicitly appended bytes may end up
further along the record than where the transaction saw them. Read the result from the
new head:

```rust
let mut tx = named::begin(&db1)?;
tx.append(key, b"[entry]")?;
let head = tx.commit()?;
let after = named::view_at(&db1, head.index)?;      // the version this commit produced
```

[`merge-functions.md`](merge-functions.md), section 3, shows how to find where the bytes
landed.

**`head.index` counts log entries, not this client's commits.** Other clients' commits
also take indexes, and each time a new primary takes over, it appends an entry that
repeats the previous root. A new partition's head is such an entry, at index 1, with an
empty tree. Use an index only to identify a version.

## 7. A commit loop

Nothing retries a transaction automatically. `named::Tx::commit` returns a rejection,
together with the new head, to its caller, and every layer below it does the same. A
client that wants to retry writes its own loop, using the following parts from
`magoidb::model`:

| Part | Description |
| --- | --- |
| `Backoff { max_attempts, first, max }` | The maximum number of attempts, and the bounds of the waits between attempts. `Backoff::default()` allows 10 attempts, with wait bounds from 2 ms to 250 ms. |
| `backoff.another_after(attempt)` | Whether attempt number `attempt` (counted from 1) may be followed by another attempt. |
| `backoff.bound(attempt)` | The upper bound of the wait after attempt `attempt`: `first` doubled `attempt - 1` times, capped at `max`. |
| `backoff.wait(&partition, attempt)` | Waits a random time up to that bound, using `Partition::pause_up_to`, and returns the time waited. |
| `worth_another_attempt(&reason)` | True for `Stale`, `Conflict`, `BaseTooOld` and `Expired`: the rejections that an attempt from the new head can cure. On a `tables` partition, use `tables::worth_another_attempt` instead, which returns false for a constraint violation ([`tables.md`](tables.md), section 8). |

A loop built from these parts:

```rust
use magoidb::engine::Head;
use magoidb::model::{Backoff, worth_another_attempt};

/// Runs `f` on a new transaction and commits it. A rejection worth another attempt
/// runs `f` again on the new head, after a wait; a commit in doubt is resumed once.
fn with_retries<T, E: From<Error>>(
    db: &Partition,
    backoff: &Backoff,
    mut f: impl FnMut(&mut named::Tx) -> Result<T, E>,
) -> Result<(T, Head), E> {
    let mut attempt = 0;
    loop {
        attempt += 1;
        let mut tx = named::begin(db)?;
        let value = f(&mut tx)?;
        let result = match tx.commit() {
            // Never run `f` again while the outcome is unknown.
            Err(Error::InDoubt(pending)) => db.resume(pending),
            other => other,
        };
        match result {
            Ok(head) => return Ok((value, head)),
            Err(Error::Rejected { reason, .. })
                if backoff.another_after(attempt) && worth_another_attempt(&reason) =>
            {
                backoff.wait(db, attempt);
            }
            Err(err) => return Err(err.into()),
        }
    }
}
```

```rust
let (n, head) = with_retries(&db1, &Backoff::default(), |tx| {
    let n = tx.len(key)?;
    tx.append(key, b"more")?;
    Ok::<_, Error>(n)
})?;
```

This loop was tested with a conflicting commit made while its first attempt was open,
and took two attempts. Its `InDoubt` arm was compiled but not run. It behaves as
follows:

- **On `Stale`, `Conflict`, `BaseTooOld` or `Expired`**, it begins a new transaction on
  the new head and runs `f` again, up to `max_attempts` attempts in total. After the last
  attempt, it returns the rejection.
- **Between attempts**, it waits a random time, up to a bound that starts at `first` and
  doubles after each attempt, up to `max`. Without this wait, writers that repeatedly
  collide on the same data can lose many rounds in a row.
- **On `InDoubt`**, it resumes the commit once. If the resume returns a response, the
  loop handles it like any other response: a rejection then means the commit was not
  added, so another attempt is safe. If the commit is still in doubt, the loop returns
  `InDoubt`. It never runs `f` again while an outcome is unknown.
- **Any other rejection or error** is returned.
- **An error from `f`** is returned unchanged, and nothing is committed: the transaction
  is dropped. `f`'s error type only needs to implement `From<Error>`.

Requirements on `f`:

- **It must tolerate running several times.** Each run receives a new transaction on a
  newer head. Read everything again from the `tx` passed in, and carry nothing over from
  an earlier run.
- **It must have no unrepeatable side effects outside the transaction**: no messages
  sent, no counters incremented, no commits to another partition.
- **It gives up by returning an error.** The loop cannot distinguish a conflict that
  will succeed next time from a rule that will never be satisfied, and uses all of its
  attempts on both. The handle does this for names: a `create` of a name that another
  commit created first is rejected as a `Conflict`, and on the next attempt `create`
  itself refuses the name (`named::Error::Exists`), which `f` returns. For a rule of the
  application's own (for example, "the balance is too low"), `f` should check the rule
  and return its own error.

Worst-case duration: each attempt can wait up to `commit_timeout` for a response, and as
long again for the resume, so the worst case is `max_attempts` × 2 × `commit_timeout`,
plus the closure's own running time and the waits between attempts. On a healthy system,
an attempt takes milliseconds.

A data model may run such a loop inside its own calls. `named` does not.

## 8. A commit in doubt

`InDoubt` means the client stopped waiting for a response. The commit may already be in
the log, may still be queued, or may never have arrived at the primary. Its
`PendingCommit` holds what is needed to ask again.

```rust
match tx.commit() {
    Ok(head) => { /* added */ }
    Err(Error::InDoubt(pending)) => match db1.resume(pending) {
        Ok(head) => { /* added, before or just now */ }
        Err(Error::Rejected { .. }) => { /* not added: the changes may be made again */ }
        Err(Error::InDoubt(pending)) => { /* still unknown: keep it and resume later */ }
        Err(other) => return Err(other),
    },
    Err(other) => return Err(other),
}
```

The rules:

1. **Resume the commit; never redo it.** Making the same changes again in a new
   transaction while the first commit may still be added can apply the changes twice.
2. **`resume` returns the true outcome.** It resends the same commit under the same
   `commit_id`. If the commit is in the log, the response is its entry. If not, the
   commit is evaluated now.
3. **After `resume` returns `Rejected`, never resume that commit again.** A rejection is
   not recorded in the log, and the primary remembers it only for one to two
   `max_base_age` periods after it last heard from the client ID, so a later `resume`
   could still add the commit. Discard every copy of the `PendingCommit` before making
   the changes again.
4. **Resume within 24 hours.** If a commit is not in the log and is resumed after its
   uncommitted blocks have expired (24 hours by default), `resume` returns `Rejected` with
   `Expired`. The commit was not added, and it is safe to re-apply the changes.
5. **A `PendingCommit` exists in memory only.** If the process ends before the outcome
   is known, the outcome can be learned only by reading the data. Where that matters,
   design the change so that its presence can be checked, or so that it is safe to apply
   twice.

The loop in section 7 follows rules 1 to 3.

## 9. Concurrent commits

- All commits to one partition have a single order: the order of the log. The version
  at each entry includes every commit before it.
- When two transactions with the same base both commit, the first is built on the head
  and is accepted. The second is no longer built on the head, so the merge function
  decides: under `HeadOnly` it is rejected as `Stale`; under `named` it is either merged
  or rejected as a `Conflict`.
- A rejected transaction loses nothing but time. When run again on the new head, it sees
  the changes of the commit that beat it.
- Many writers on one partition queue for that partition's single merge worker. If they
  conflict repeatedly, each failed attempt wastes a flush and a round trip. Reduce the
  conflicts (smaller transactions, appends instead of rewrites, a partition type that
  merges) or spread the data over more partitions
  ([`introduction.md`](introduction.md), section 6).

## 10. Reading

A read needs no commit and takes no part in the pipeline described above.

- `named::view(&partition)` reads the head's version, and
  `named::view_at(&partition, index)` reads an earlier version. Each view is fixed: no
  later commit changes what it reads.
- A transaction that only reads is equivalent to a view at its base, and its `commit`
  sends nothing.
- To read several records as of the same moment, read them all from one view.
- To return to the same version later, keep `view.head().index`.
- To read the version that was the newest at some time in the past, ask
  `partition.version_at(time)` for its `Head`, and open its `index`.
