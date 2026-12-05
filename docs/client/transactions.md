# Client guide: the transaction pipeline

What happens to a transaction between `begin` and the answer to `commit`, what each
outcome means, and what the caller does about it. Read
[`introduction.md`](introduction.md) first. The decision in the middle, the merge
function, has a file of its own: [`merge-functions.md`](merge-functions.md).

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

One thing to hold on to: **the client builds the whole new version first, and the
partition only decides whether its root joins the log.** Until then the new blocks are
stored but nothing names them, so nobody can see them.

## 2. Begin

`named::begin` checks that the partition is of the type `named`, then asks the
partition's primary for the head and opens a tree at its root. That head is the
transaction's *base* (`base()`).

- The transaction reads the base version, plus its own edits. A commit that others make
  after `begin` is not seen, so every read in one transaction is of one version.
- It takes a set of clients from the pool, and holds it until it ends.

## 3. Edit

Edits change a tree in the transaction's memory. Nothing is sent to the partition, and
dropping the transaction discards everything.

Under the handle, the tree transaction notes each record it edits, with the kind of
edit: its *edit log*, held in memory only. At commit, `named` turns it into its *write
set*, which its merge function reads:

| Edit | Noted as | In the write set |
| --- | --- | --- |
| `append`, `RecordMut::append`, writes to an `Appender` | `Appended` | `Appended` |
| `compact` (when it changed something) | `Compacted` | `Compacted` |
| Everything else: `put`, `remove`, `insert`, `delete`, `overwrite`, `Write` on a `RecordMut`, and its `insert`, `delete`, `insert_zeros`, `truncate` | `Changed` | `Replaced` |
| Two different kinds on one record in one transaction | `Changed` | `Replaced` |
| An edit of no bytes, removing a missing record, and any read | Nothing | Nothing |

An edit that fails is still noted, since it may have changed part of the record.

The kind matters when another client commits first: an appended record can still merge
with a change to the same record, a replaced one cannot
([`merge-functions.md`](merge-functions.md), section 3). A write at the record's end
that is not one of the explicit appends counts as Replaced.

The names go in a second record, `named`'s *operation log*: `create`, `delete_name` and
`open` each add an entry to it, which the merge function replays on the head.
`delete_name` also puts the name's record in the write set as Replaced, even when the
record was empty.

## 4. Commit, on the client

`named::Tx::commit` does these in order:

1. If a name call failed part way, it returns `named::Error::Interrupted`, and sends
   nothing.
2. If anything is pending, it writes `named`'s metadata into the tree: the operation
   log at the system key `named::LOG` (or it removes that record, if nothing was
   logged), then the write set at `named::WRITE_SET`: a change for each record the
   transaction edited, from its edit log, the model's four metadata keys left out,
   and the key of each name it deleted declared as replaced, even if that record was
   empty; then the stamp at `named::STAMP`, the index of the base, without which the
   merge refuses the commit.
3. If an edit of the transaction failed, through the transaction or a record handle
   (one dropped with bytes it could not apply included), it returns the first such
   error, and sends nothing: an edit can fail part way and leave some of its changes.
   A refusal that changed nothing, such as an offset past the end, counts too.
4. If nothing is pending, it returns the base and sends nothing. A transaction that only
   read is free.
5. It flushes the tree. The new blocks go to the block servers. An error here is
   `Error::Tree`, and the commit was never sent.
6. It sends `Commit` with the base and the new root to the primary, under a `commit_id`
   that names this commit and no other, and waits for the answer.

`commit` takes the transaction by value. Whatever the answer, the transaction is over.

## 5. What the primary does

**Checks on arrival**, in this order. The first that applies answers:

| Check | Answer |
| --- | --- |
| This server is not the partition's primary now, or has not finished taking over | The client finds the primary again and sends the commit again. The caller does not see this. |
| This commit was given a final rejection, and nothing later under its client id has been answered or queued since | The same rejection again, while the primary remembers the client id (below). |
| The commit is already waiting | Nothing. The answer will come. |
| An entry with this `commit_id` is in the log after the commit's base | `Committed` with that entry. This is what makes sending a commit twice safe. |
| An entry of a later commit under the same client id is in the log after the base | Rejected `Superseded` |
| A later commit under the same client id has been answered or queued | Rejected `Superseded` |
| The base is not an entry of this log | Rejected `UnknownBase` |
| The base stopped being the head more than `max_base_age` ago (an hour by default) | Rejected `BaseTooOld` |
| `max_queue` commits are waiting (64 by default) | `Busy`. The client sends it again. |
| Otherwise | Queued |

**The log is searched from the commit's base to the head**, so a commit sent again is
found only on the base it was first sent on. `PartitionClient` and `resume` always send
it so, since a `PendingCommit` keeps its base: then the commit's entry, and that of any
later commit under its client id, comes after it. A search over many entries (a
transaction left open for a million commits) goes on a million entries at a time, all of
a partition's searches together, and the commit waits meanwhile. While `max_queue`
commits wait for their searches, another whose search would wait is `Busy`, and the
client sends it again.

**The primary forgets a client id** it has not heard from in one to two `max_base_age`s
(one to two hours by default), and the rejection it gave with it. A copy of a rejected
commit that arrives later than that is looked at again: rule 3 of section 8 says never
to send one.

A base that is still the head has no age, however old it is, nor has one with the head's
root. An idle partition never rejects a transaction for being slow. A base's age can come
out up to a thousandth of `max_base_age` too young (3.6 seconds of an hour), never too
old.

**Evaluation.** Commits to one partition are evaluated one at a time, in the order they
were queued. The worker runs the type's merge function on three trees: the base, the
head, and the proposal (the client's new root). It answers:

- **Accept**: take the client's root as it is. Only possible when the base is still the
  head.
- **Merge**: take a new tree, which the function built on the head from the client's
  changes. The worker stores it before answering.
- **Reject**, with a reason.

**The log.** On accept or merge the primary appends an entry with the next index and
the root, and sends it to the other servers that hold the partition. Once a majority of
them hold it, the entry is committed: it is the new head, and the client is answered.
The primary does not start on the next commit until then, so the head a function sees
is always a committed entry.

On a rejection nothing is added. The blocks the client wrote are left behind unused.

## 6. Outcomes

| `commit` returns | Was it added? | What the caller does |
| --- | --- | --- |
| `Ok(head)` | Yes, as entry `head.index`. | Carry on from `head`. |
| `Err(Rejected { reason, head })` | No. The changes are lost. | Depends on the reason, below. `head` is the head at the time of the rejection. |
| `Err(InDoubt(pending))` | Unknown. No answer came within `commit_timeout` (60 seconds by default). | `Partition::resume(pending)`. **Never** do the changes again. Section 8. |
| `Err(Tree(_))` | No. An edit of the transaction failed (its error, the first if there were several), or the flush failed, and nothing was sent. | Start again. The changes are lost. |
| `Err(Partition(_))` | No. The partition service could not be reached. | Start again later. The changes are lost. |

Rejection reasons:

| Reason | Meaning | What to do |
| --- | --- | --- |
| `Stale` | The type takes only commits built on the head, and someone committed first. | Start again from the new head (section 7). |
| `Conflict(detail)` | The type's merge function refused. For `named`, the detail is below. | Start again from the new head (section 7). If the function refuses for a reason another attempt cannot cure, stop instead. |
| `BaseTooOld` | The base has been out of date for longer than `max_base_age`. | Start again from the new head (section 7). |
| `UnknownBase` | The base is not in this partition's log. A base read from the head never gets this. | A fault. Do not repeat it. |
| `Superseded` | The commit was not added, and a later commit under the same client id has been answered. This API retires a client id once a commit of its ends in doubt, so it should not arise here. | Treat as not added, and do not resume it again. |

A `named` conflict's detail is one of:

- the key of a record that both sides changed, 16 bytes little-endian;
- a name the merge refused, `[kind u8][name]`: kind 0 for a `create` of a name another
  commit created first, 1 for a `delete_name` of a name another commit deleted first, 2
  for an `open` of a name another commit deleted first;
- nothing, for metadata that does not decode or a catalog that does not read as a set
  of names, which a transaction made through the handle does not cause.

A refused name is reported ahead of a record's conflict. The two forms can have the
same length: a name of 15 bytes gives a detail of 16 bytes, and so does a key. A
transaction that logged no name gets only keys.

Two more reasons exist, `Busy` and `Unavailable` (the merge worker failed or ran out of
time). The client sends such a commit again by itself, with the same `commit_id`, so
the caller never sees them. If they go on until `commit_timeout`, the result is
`InDoubt`.

**When the answer is `Ok`, the committed root may not be the one the transaction
built.** After a merge it is a tree that also holds what others committed in between.
Usually that makes no difference, but explicitly appended bytes may sit further along
the record than the transaction saw them. Read the result from the new head:

```rust
let mut tx = named::begin(&db1)?;
tx.append(key, b"[entry]")?;
let head = tx.commit()?;
let after = named::view_at(&db1, head.index)?;      // the version this commit produced
```

[`merge-functions.md`](merge-functions.md), section 3, shows how to find where the
bytes landed.

**`head.index` counts log entries, not this client's commits.** Other clients' commits
take indexes, and each time a new primary takes over it adds an entry that repeats the
root before it. A new partition's head is such an entry, at index 1, with an empty
tree. Use an index only to name a version.

## 7. A commit loop

Nothing runs a transaction again. `named::Tx::commit` returns a rejection, with the new
head, to its caller, and so does every layer below it. A client that wants another
attempt writes a loop, from the parts in `db::model`:

| Part | What it is |
| --- | --- |
| `Backoff { max_attempts, first, max }` | How many attempts at most, and the bounds of the waits between them. `Backoff::default()` is 10 attempts, with waits bounded from 2 ms to 250 ms. |
| `backoff.another_after(attempt)` | Whether attempt `attempt`, counted from 1, may be followed by another. |
| `backoff.bound(attempt)` | The bound of the wait after attempt `attempt`: `first` doubled `attempt - 1` times, at most `max`. |
| `backoff.wait(&partition, attempt)` | Waits a random time up to that bound, through `Partition::pause_up_to`, and returns the wait. |
| `worth_another_attempt(&reason)` | True for `Stale`, `Conflict` and `BaseTooOld`, the rejections an attempt from the new head can cure. On a `tables` partition use `tables::worth_another_attempt` instead, which says no to a constraint violation ([`tables.md`](tables.md), section 8). |

A loop made of them:

```rust
use db::magoi::Head;
use db::model::{Backoff, worth_another_attempt};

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

It was run with a conflicting commit made while its first attempt was open, and took
two attempts; its `InDoubt` arm was compiled only. What it does:

- **On `Stale`, `Conflict` or `BaseTooOld`** it begins a new transaction on the new
  head and runs `f` again, up to `max_attempts` times in all. After the last attempt it
  returns the rejection.
- **Between attempts** it waits a random time, up to a bound that starts at `first` and
  doubles each time up to `max`. Without the wait, writers that keep meeting on the
  same data can lose many rounds in a row.
- **On `InDoubt`** it resumes the commit once. If that answers, it carries on as for
  any answer: a rejection then means the commit was not added, so another attempt is
  safe. If the commit is still in doubt, it returns `InDoubt`. It never runs `f` again
  while an outcome is unknown.
- **Any other rejection, and any other error**, is returned.
- **An error from `f`** is returned as it is, and nothing is committed: the transaction
  is dropped. `f`'s error type only needs `From<Error>`.

What this asks of `f`:

- **It can run several times.** Each run gets a new transaction on a newer head. Read
  everything again from the `tx` given; carry nothing over from an earlier run.
- **No effects outside the transaction** that cannot be repeated: no messages sent, no
  counters bumped, no commits to another partition.
- **Give up by returning an error.** The loop cannot tell a conflict that will pass
  next time from a rule that will never pass, and tries all its attempts on both. The
  handle does this for names: a `create` of a name that another commit created first
  is a `Conflict`, and on the next attempt `create` itself refuses the name
  (`named::Error::Exists`), which `f` returns. For a rule of the application's own (the
  balance is too low), `f` should check and return its own error.

How long it can take: each attempt can wait `commit_timeout` for an answer and as long
again for the resume, so the worst case is `max_attempts` times two `commit_timeout`s,
plus the closure's own time and the waits. With a healthy system an attempt takes
milliseconds.

A data model may run such a loop inside its own calls. `named` does not.

## 8. A commit in doubt

`InDoubt` means the client stopped waiting. The commit may be in the log, may still be
queued, or may never have arrived. Its `PendingCommit` holds what is needed to ask
again.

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

1. **Resume it; never redo it.** Making the changes again in a new transaction while the
   first may still be added can apply them twice.
2. **`resume` gives the true answer.** It sends the same commit under the same
   `commit_id`. If the commit is in the log, the answer is its entry. If not, it is
   evaluated now.
3. **After `resume` answers `Rejected`, never resume that commit again.** A rejection is
   not recorded in the log, and the primary remembers it only for one to two
   `max_base_age`s after it last heard from the client id, so a later `resume` could still
   add it. Throw away every copy of the `PendingCommit` before making the changes again.
4. **A `PendingCommit` lives in memory only.** If the process ends first, the outcome
   can be learned only by reading the data. Where that matters, make the change one
   whose presence can be checked, or one that is safe to make twice.

The loop of section 7 follows rules 1 to 3.

## 9. Commits at the same time

- Commits to one partition are in one order: the log's. An entry's version holds every
  commit before it.
- When two transactions with the same base both commit, the first is built on the head
  and is accepted. The second is no longer on the head, and the merge function decides:
  `Stale` under `HeadOnly`; merged or `Conflict` under `named`.
- A rejected transaction loses nothing but time. Run again on the new head, it sees
  what beat it.
- Many writers on one partition queue for its one worker. If they keep conflicting,
  each attempt costs a flush and a round trip that is thrown away. Lower the conflicts
  (smaller transactions, appends instead of rewrites, a type that merges) or spread the
  data over more partitions ([`introduction.md`](introduction.md), section 6).

## 10. Reading

A read needs no commit and takes no part in any of this.

- `named::view(&partition)` is the head's version, and `named::view_at(&partition,
  index)` an earlier one. Each is fixed: no later commit changes what it reads.
- A transaction that only reads is the same as a view at its base, and its `commit`
  sends nothing.
- To read several records as of one moment, read them all from one view.
- To come back to the same version later, keep `view.head().index`.
