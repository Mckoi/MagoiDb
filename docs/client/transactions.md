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
 commit     write the write set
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

`Partition::begin` asks the partition's primary for the head and opens a tree at its
root. That head is the transaction's *base* (`Tx::base`).

- The transaction reads the base version, plus its own edits. A commit that others make
  after `begin` is not seen, so every read in one transaction is of one version.
- It takes a set of clients from the pool, and holds it until it ends.

## 3. Edit

Edits change a tree in the transaction's memory. Nothing is sent to the partition, and
dropping the transaction discards everything.

In a `records` partition the transaction also notes, for each record it edits, what
kind of change it made. This becomes the *write set*, which the merge function reads:

| Edit | Noted as |
| --- | --- |
| `Tx::append`, `RecordMut::append`, writes to an `Appender` | Appended |
| `Tx::compact` (when it changed something) | Compacted |
| Everything else: `put`, `remove`, `insert`, `delete`, `Write` on a `RecordMut`, and its `insert`, `delete`, `insert_zeros`, `truncate` | Replaced |
| Two different kinds on one record in one transaction | Replaced |
| An edit of no bytes, and any read | Nothing |

The kind matters when another client commits first: an appended record can still merge
with a change to the same record, a replaced one cannot
([`merge-functions.md`](merge-functions.md), section 3). A write at the record's end
that is not one of the explicit appends counts as Replaced.

In a partition of any other type the transaction notes nothing. A type of your own
writes its write set itself with `put_system`.

## 4. Commit, on the client

`Tx::commit` does these in order:

1. If a record handle was dropped with bytes it could not apply, it returns that error.
2. If nothing is pending, it returns the base and sends nothing. A transaction that only
   read is free.
3. In a `records` partition it writes the write set into the tree, at the system key
   `WRITE_SET`.
4. It flushes the tree. The new blocks go to the block servers. An error here is
   `Error::Tree`, and the commit was never sent.
5. It sends `Commit` with the base and the new root to the primary, under a `commit_id`
   that names this commit and no other, and waits for the answer.

`commit` takes the transaction by value. Whatever the answer, the transaction is over.

## 5. What the primary does

**Checks on arrival**, in this order. The first that applies answers:

| Check | Answer |
| --- | --- |
| This server is not the partition's primary now, or has not finished taking over | The client finds the primary again and sends the commit again. The caller does not see this. |
| An entry with this `commit_id` is in the log | `Committed` with that entry. This is what makes sending a commit twice safe. |
| This commit was already given a final answer | The same answer again. |
| The commit is already waiting | Nothing. The answer will come. |
| A later commit under the same client id has been answered or queued | Rejected `Superseded` |
| The base is not an entry of this log | Rejected `UnknownBase` |
| The base stopped being the head more than `max_base_age` ago (an hour by default) | Rejected `BaseTooOld` |
| `max_queue` commits are waiting (64 by default) | `Busy`. The client sends it again. |
| Otherwise | Queued |

A base that is still the head has no age, however old it is. An idle partition never
rejects a transaction for being slow.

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
| `Err(Tree(_))` | No. The flush failed, and nothing was sent. | Start again. The changes are lost. |
| `Err(Partition(_))` | No. The partition service could not be reached. | Start again later. The changes are lost. |

Rejection reasons:

| Reason | Meaning | What to do |
| --- | --- | --- |
| `Stale` | The type takes only commits built on the head, and someone committed first. | Start again from the new head. `transact` does. |
| `Conflict(detail)` | The type's merge function refused. For `records`, `detail` is the key of a record that both sides changed, 16 bytes little-endian. | Start again from the new head. `transact` does. If the function refuses for a reason another attempt cannot cure, stop instead. |
| `BaseTooOld` | The base has been out of date for longer than `max_base_age`. | Start again from the new head. `transact` does. |
| `UnknownBase` | The base is not in this partition's log. A base read from the head never gets this. | A fault. Do not repeat it. |
| `Superseded` | The commit was not added, and a later commit under the same client id has been answered. This API retires a client id once a commit of its ends in doubt, so it should not arise here. | Treat as not added, and do not resume it again. |

Two more reasons exist, `Busy` and `Unavailable` (the merge worker failed or ran out of
time). The client sends such a commit again by itself, with the same `commit_id`, so
the caller never sees them. If they go on until `commit_timeout`, the result is
`InDoubt`.

**When the answer is `Ok`, the committed root may not be the one the transaction
built.** After a merge it is a tree that also holds what others committed in between.
Usually that makes no difference, but explicitly appended bytes may sit further along
the record than the transaction saw them. Read the result from the new head:

```rust
let mut tx = db1.begin()?;
tx.append(key, b"[entry]")?;
let head = tx.commit()?;
let after = db1.view_at(head.index)?;      // the version this commit produced
```

[`merge-functions.md`](merge-functions.md), section 3, shows how to find where the
bytes landed.

**`head.index` counts log entries, not this client's commits.** Other clients' commits
take indexes, and each time a new primary takes over it adds an entry that repeats the
root before it. A new partition's head is such an entry, at index 1, with an empty
tree. Use an index only to name a version.

## 7. `transact`

```rust
let (value, head) = db1.transact(|tx| {
    let n = tx.len(key)?;
    tx.append(key, b"more")?;
    Ok::<_, Error>(n)
})?;
```

`Partition::transact(f)` begins a transaction, runs `f` on it, commits, and returns
`f`'s value with the new head.

- **On `Stale`, `Conflict` or `BaseTooOld`** it begins a new transaction on the new
  head and runs `f` again, up to `max_attempts` times in all (10 by default). After the
  last attempt it returns the rejection.
- **Between attempts** it waits a random time, up to a bound that starts at
  `retry_backoff` (2 ms) and doubles each time up to `max_backoff` (250 ms). Without the
  wait, writers that keep meeting on the same data can lose many rounds in a row.
- **On `InDoubt`** it resumes the commit once. If that answers, it carries on as for any
  answer. If the commit is still in doubt, it returns `InDoubt`. It never runs `f` again
  while an outcome is unknown.
- **Any other rejection, and any other error**, is returned.
- **An error from `f`** is returned as it is, and nothing is committed. `f`'s error type
  only needs `From<Error>`.

What this asks of `f`:

- **It can run several times.** Each run gets a new transaction on a newer head. Read
  everything again from the `tx` given; carry nothing over from an earlier run.
- **No effects outside the transaction** that cannot be repeated: no messages sent, no
  counters bumped, no commits to another partition.
- **Give up by returning an error.** `transact` cannot tell a conflict that will pass
  next time from a rule that will never pass, and tries all its attempts on both. If `f`
  can see that the change is not allowed (the key exists, the balance is too low), it
  should check and return its own error.

How long it can take: each attempt can wait `commit_timeout` for an answer and as long
again for the resume, so the worst case is `max_attempts` times two `commit_timeout`s,
plus the closure's own time and the waits. With a healthy system an attempt takes
milliseconds.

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
   not recorded in the log, so a later `resume` could still add it. Throw away every
   copy of the `PendingCommit` before making the changes again.
4. **A `PendingCommit` lives in memory only.** If the process ends first, the outcome
   can be learned only by reading the data. Where that matters, make the change one
   whose presence can be checked, or one that is safe to make twice.

`transact` follows rules 1 to 3 by itself.

## 9. Commits at the same time

- Commits to one partition are in one order: the log's. An entry's version holds every
  commit before it.
- When two transactions with the same base both commit, the first is built on the head
  and is accepted. The second is no longer on the head, and the merge function decides:
  `Stale` under `HeadOnly`; merged or `Conflict` under `records`.
- A rejected transaction loses nothing but time. It runs again on the new head, where
  it sees what beat it.
- Many writers on one partition queue for its one worker. If they keep conflicting,
  each attempt costs a flush and a round trip that is thrown away. Lower the conflicts
  (smaller transactions, appends instead of rewrites, a type that merges) or spread the
  data over more partitions ([`introduction.md`](introduction.md), section 6).

## 10. Reading

A read needs no commit and takes no part in any of this.

- `Partition::view()` is the head's version, and `view_at(index)` an earlier one. Each
  is fixed: no later commit changes what it reads.
- A transaction that only reads is the same as a view at its base, and its `commit`
  sends nothing.
- To read several records as of one moment, read them all from one view.
- To come back to the same version later, keep `view.head().index`.
