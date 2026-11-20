# Data models: design plan

This is a plan for a layer between the client and the tree transaction: the *data
model*. A model owns a partition type. It decides how the key space is laid out, gives
the client an API made for one kind of work (records, a file system, tables), and
supplies the merge function for its type. The client no longer reaches the tree
transaction:

```text
[Client] -> [Data model] -> [Tree transaction (magoi)] -> [B-tree]
```

Beside the models it plans a *model library*: the parts every model author would
otherwise write again. The build steps' reports are under
[Implementation notes](#implementation-notes).

Decisions that came from you are marked **(decided)**. Points you accepted when I
proposed them are marked **(agreed)**. Everything else is my choice, and the ones that
matter are listed in [Assumptions to confirm](#assumptions-to-confirm). Every name in
this plan is my choice.

**Status:** written on 20 November 2026, against `d07caff` with a clean working tree,
and revised the same day after you said that `records` need not be kept and that the
library should have one partition type (section 14). The first sixteen assumptions
are answered: you accepted fifteen as written, one of them with a condition the plan
already met, and changed one (the reference model has no retry loop). A second reader
then reviewed the plan against the code, the same day, and you asked for it to be
revised for what the review found. Those changes are listed under
[From the review](#from-the-review), with eleven more assumptions (17 to 27), which
you accepted as written, also on 20 November 2026. Every assumption is answered.
Build step 1 was built on 20 November 2026, and you said to build step 2 the same
day, and then steps 3 to 6. Their reports are under
[Implementation notes](#implementation-notes).

Ten things are easy to miss:

- **The `records` type is retired.** One reference model, `named`, takes its place:
  everything `records` does, and a catalog of names that uses the operation log
  (section 14).

- **`src/btree.rs` does not change.** It already knows nothing of write sets or system
  keys. What you called the BTree layer is `magoi::Tx` and `magoi::Partition`, the tree
  transaction, and that is the layer this plan strips (section 5).
- **Off the head, the merged tree is the head plus what the merge puts into it.**
  Nothing else of the proposal survives. A key the transaction edited that is neither
  replayed from the log nor declared as a record change is lost, silently (section 9,
  "The coverage rule").
- **A violation must be a rejection, never an error.** A merge function that returns
  an error is answered `Unavailable`, which the partition client sends again until
  `commit_timeout`, and the commit ends in doubt although it can never be added
  (section 10).
- **One tree, one borrow.** The merge function is given one `&mut BTree`. A read
  handle on the base, the head or the proposal cannot be open while the merged tree is
  edited, so a merge reads, lets go, then edits (section 7).
- **A commit that logs nothing must still clear the log.** The log and the write set
  are records that each commit overwrites. Left alone, the next merge would replay the
  commit before (section 9).
- **On the head, nothing is replayed.** A proposal built on the head is accepted as it
  is, so the client's own checks are trusted, as `Records` trusts a write set's
  declarations today (section 9).
- **Replay runs inside `evaluate_timeout`,** on the primary's one worker, one commit
  at a time. A log too long to replay in 30 seconds can commit only on the head
  (section 9).
- **`Registry::new()` stops registering `records`.** A type with no function gets
  `HeadOnly`, which is safe and never merges, so a system started without its models
  rejects as `Stale` what it should merge (section 13).
- **A delete declares its record's key even when it removed nothing.** Removing a
  missing record notes nothing in the edit log. Without the declaration, a delete
  would merge past another client's append to a record that was empty, and leave a
  record with no name (section 14).

## 1. Terms

| Term | Meaning |
| --- | --- |
| **Tree transaction** | `magoi::Tx`: a tree opened at a partition's head, edited in memory, committed as one entry. After this plan it knows nothing about keys. |
| **Data model**, **model** | The code that owns one partition type: a client handle over a tree transaction, and the type's merge function. |
| **Model library** | `db::model`: what models share (section 4). It decides nothing about what a model's data means. |
| **Handle** | What a model gives the client in place of a tree transaction, for example `named::Tx`. |
| **Edit log** | The tree transaction's own list of the keys it edited, each with the kind of edit. In memory only. |
| **Record change** | One entry of a write set: `Replaced`, `Appended { from }` or `Compacted { upto }`, as today. |
| **Record-level merge** | Today's `Records` rules, applied to a list of record changes. |
| **Operation log**, **log** | A record in which a model stores what a transaction did, as entries the model defines. |
| **Action** | A log entry that changes something when replayed. |
| **Assertion** | A log entry that changes nothing and can fail: something the transaction relied on. |
| **Replay** | The merge function applying a proposal's log entries, in order, to a tree opened at the head. |
| **Violation** | A replayed entry that cannot be applied to the head: a name that exists, a row that is gone. |

## 2. What was decided

From your messages of 20 November 2026:

- **The layering** **(decided)**: the client talks to a model, the model to the tree
  transaction. The model decides how the key space is organised. The merge function
  wraps the model, so that it has an interface like the client's.
- **The write set leaves the tree transaction** **(decided)**. The tree transaction
  knows nothing of key allocation or of a partition's type, `WRITE_SET` included.
- **No automatic retry below the model** **(decided)**. What to do with a rejected
  commit is the model's choice: run again, or hand the rejection to its client.
  Dropping the transaction on a rejection is acceptable.
- **The partition client's resend stays** **(decided)**: one commit, sent again under
  the same `commit_id` on silence, `Busy`, `Unavailable` and a change of primary,
  until `commit_timeout`.
- **System keys are the model's choice** **(decided)**. A shared representation stays,
  which a model may adopt. A key that every layer must know may become a true system
  key later.
- **Merges that are not record-level are written by the model** **(decided)**: the
  merge function sees what the proposal did and makes the same changes on the head. A
  change that cannot be made there (a file created twice, a file deleted twice) fails
  the commit as a constraint violation.
- **The operation log** **(decided)**: a model keeps a log of a transaction's actions,
  which the merge replays. Relational models with strict constraints need it.
- **Assertions are the model author's** **(decided)**. The library's part ends at the
  log and the place in the merge where it is checked.
- **The library's contents** **(agreed)**: the log container, the replay loop, the
  record-level merge with the append graft, a backoff helper, and one read and write
  interface shared by the client side and the merge side (section 4's table).
- **One reference type, and `records` retired** **(decided)**. You first agreed to
  `records` rebuilt on the library as the reference model, and then said that it need
  not be kept if one reference type can take in what it does, and that the library
  should not gather many partition types.

## 3. Where things are today

| What | Where |
| --- | --- |
| The write set map, `Noted`, the `RECORDS` test at `begin`, the write set written in `send` | `magoi/tx.rs` |
| `check_key` on every edit, `put_system`, `Error::SystemKey` | `magoi.rs`, `magoi/tx.rs`, `magoi/record.rs`, `magoi/error.rs` |
| `RecordMut` and `Appender` reporting each edit through `Tx::note_as` | `magoi/record.rs` |
| `Keys` ending at the first system key | `magoi/view.rs` |
| `Partition::transact` and its three settings | `magoi.rs` |
| `SYSTEM_KEYS`, `WRITE_SET`, `is_system_key`, `Records`, `RECORDS`, `Change`, the write set's codec, `write_write_set`, and the test switch `DB_BREAK_APPEND_HEAD_CHECK` (`head_check_broken`) | `partition/merge.rs` |
| `write_write_set` called | `magoi/tx.rs`, `partition/merge.rs`, `bin/load/scenarios.rs`, and the tests that build proposals by hand: `partition/merge/tests.rs`, and `local`, `merges`, `model` and `support` in `partition_tests/` |
| `Registry::new()` registering `Records` | `partition/merge.rs`, called by `magoi/local.rs`, `test_support.rs`, `bin/load/cluster.rs`, `partition/merge/tests.rs`, `partition_tests/by_hand.rs` (twice) and `partition_tests/local.rs`. `Registry::empty()` is called only by `new()` |

`partition.rs` only maps a type to a factory, and the worker only runs what it is
given, so neither knows a key. Three things retry today, and only the first two go:

1. `Partition::transact` runs its closure again on `Stale`, `Conflict` or
   `BaseTooOld`, up to `max_attempts`, after a random wait.
2. `transact` resumes a commit in doubt once.
3. `PartitionClient::resume` sends one commit again until it has a final answer or
   `commit_timeout` passes. It stays **(decided)**.

## 4. The layers

```text
application
  |
model          db::model::named, the one in the library  one per partition type
  |   \
  |    model library   db::model                         shared by every model
  |   /
collections    lists, sets and maps, each in one record  over Snapshot and Edit
  |
magoi          Magoi, Partition, Tx, View, the handles   no key rules, no retry
  |
partition      the commit log, the worker, MergeFunction, Registry, HeadOnly
  |
btree          unchanged
```

A module names only modules below it. The merge function of a model is called by the
worker, in `partition`, through the `MergeFunction` trait as today. `collections`
names `magoi` only, as now. The reference model keeps its catalog with it (section
14), and the library names it in one place, to turn its errors into a `Stop` (section
10).

What the library gives and what the author gives **(agreed)**:

| The library | The model author |
| --- | --- |
| The log container: gather entries, store them at commit, read them in the merge | The entry type and its encoding, actions and assertions alike |
| The replay loop, which hands each entry to the model with the base, the head and the proposal in reach | What each entry does or checks, and what counts as a violation |
| Record-level merges and the append graft | Which keys use them, and the key layout |
| The backoff helper | Whether to retry, and when to hand a rejection to the client |
| The read and write interface for the client side and the merge side | The model's API and its commit |

## 5. The tree transaction after the change

`magoi` keeps `Magoi`, `Partition`, `Tx`, `View`, `Record`, `RecordMut`, `Appender`,
`Keys`, the pool, and `Partition::resume`.

**Removed:**

- The write set map, the `RECORDS` test, and writing the write set at commit.
- `check_key`: every edit takes any key. `put_system` goes, since `put` now does what
  it did. `Error::SystemKey` goes.
- `Keys` yields every key, the top 65,536 included.
- `Partition::transact`, and `Settings::max_attempts`, `retry_backoff` and
  `max_backoff`.
- The re-exports of `RECORDS`, `SYSTEM_KEYS` and `WRITE_SET`.

**Added:**

- **The edit log** **(agreed)**, on your condition that it is held in memory only,
  for a model's commit to process: it is never stored and never sent. `Noted` becomes
  the public `EditKind` (`Changed`, `Appended`,
  `Compacted`), and `Tx::edits()` gives each edited key with its kind, in key order.
  The rules are today's: the kind is decided before the edit runs, two kinds on one
  key make `Changed`, an edit of no bytes notes nothing, and a compaction that fails
  is noted. It is kept for every transaction, whatever the type. It names tree calls,
  not a key layout, so it tells the tree transaction nothing about the model. It is
  how a model learns of edits made through `RecordMut` and `Appender`, which apply
  gathered bytes at moments only the handle knows.
- `Tx::has_pending()`, so that a model writes no metadata for a transaction that
  changed nothing, and `Tx::base_len(key)`, the record's length in the base, which a
  write set's `from` and `upto` need.
- `Partition::pause_up_to(bound)`, a random wait up to `bound` on a client set's
  endpoint, so that the library's backoff waits in simulated time under the simulator
  (section 11).
- `Error::Model`, which carries a model's own error through the shared interface
  (section 10).

**Unchanged:** `commit(self)` flushes, sends one commit and returns the head or the
error. A rejection drops the transaction **(decided)**. A commit in doubt is resumed
with `Partition::resume`, by whoever holds the `PendingCommit`.

`Partition::begin` stays public **(agreed)**, because a model written outside this
crate needs it.
The client guide tells applications to use a model.

## 6. The shared interface: `Snapshot` and `Edit`

Model code that runs on the client and again in the merge is written against two
traits in `magoi`. `Snapshot` exists today; it changes its associated type from the
connector to the block store, because the worker has a store and no connector.

```rust
pub trait Snapshot {
    type Store: BlockStore;
    fn record(&self, key: RecordKey) -> Result<Record<'_, Self::Store>, Error>;
    fn len(&self, key: RecordKey) -> Result<u64, Error>;            // provided
    fn keys(&self, range: impl RangeBounds<RecordKey>) -> Keys<'_, Self::Store>;
}

pub trait Edit: Snapshot {
    fn put(&mut self, key: RecordKey, bytes: &[u8]) -> Result<(), Error>;
    fn insert(&mut self, key: RecordKey, offset: u64, bytes: &[u8]) -> Result<(), Error>;
    fn delete(&mut self, key: RecordKey, offset: u64, n: u64) -> Result<(), Error>;
    fn overwrite(&mut self, key: RecordKey, offset: u64, bytes: &[u8]) -> Result<(), Error>;
    fn append(&mut self, key: RecordKey, bytes: &[u8]) -> Result<(), Error>;
    fn compact(&mut self, key: RecordKey) -> Result<bool, Error>;
}
```

| Type | `Snapshot` | `Edit` |
| --- | --- | --- |
| `magoi::Tx<C>` | yes, its own edits included | yes |
| `magoi::View<C>` | yes | no |
| `model::At<'_, S>`: the worker's tree at the base, the head or the proposal | yes | no |
| `model::Merge<'_, S>`: the worker's tree being merged | yes, its edits so far included | yes |
| A model's handle, such as `named::Tx<C>` | yes | yes, with the model's key rules |

What this needs:

- `Record<'a, C>` and `Keys<'a, C>` become `Record<'a, S>` and `Keys<'a, S>`, over the
  store. `Record` already holds only a `&BTree` and a `Cursor`, and `BTree::cursor_at`
  makes a cursor on a stored version, so a `Record` at any snapshot works on the
  worker. `Keys` gains the version it reads (`next_key_after_at`). `Keys` is one type,
  so a model's handle that leaves keys out of its `keys` can only end the range
  early. That is enough for the system range, which is the top of the key space, and
  not for a model that scatters its metadata among its data.
- `RecordMut` and `Appender` stay on `magoi::Tx` and are not part of `Edit`. A model's
  handle may hand them to its client. Nothing replayed in a merge streams: record
  contents cross by grafts (section 8).
- `overwrite` is new as a call. Collections make it today through a `RecordMut`.
  **(agreed)** It replaces `bytes.len()` bytes from `offset`, all of which must be in the record, and
  is `OutOfBounds` otherwise: unlike a `RecordMut`'s write, it never extends the
  record. On a `Tx` its kind is `Changed`, and an overwrite of no bytes notes nothing.

## 7. The merge side: `Merge`

`MergeFunction::evaluate(&mut self, job, tree)` keeps its signature, and the worker
does not change. A model's function wraps what it is given:

```rust
let mut merge = model::Merge::new(job, tree);
```

`Merge<'a, S>` holds the `&mut BTree<S>`, open at the head, and the `Proposal`.

- `merge.base()`, `merge.head()` and `merge.proposal()` give an `At`, a `Snapshot` of
  that version. Each borrows the `Merge`, so it must be let go before the next edit.
  Reads return owned bytes, and a whole record is taken by graft, so this costs
  nothing a model needs.
- `Merge` is an `Edit`: its edits build the merged tree, and its own `Snapshot` reads
  the merged tree so far. This is the head as the replay has changed it, which is what
  a constraint must be checked against.
- The calls with no client counterpart are methods of `Merge`: `unchanged(key)`
  (`same_record_at` of the base and the head), `same_prefix(key, len)`, `take(key)`
  (`clone_record` from the proposal), `graft(from, key, offset)` (`clone_suffix`), and
  the record-level `check` and `apply` of section 8.
- `merge.tree()` gives the tree itself, for a model that needs a call the library
  does not wrap.

The worker's rules stand: `Accept` is legal only when the base is the head, a merged
tree is flushed before the worker answers, and after any answer the tree's pending
changes are discarded. So a replay that stops part way needs no clean-up.

## 8. Record-level merges

Today's `Records::evaluate` becomes library code that takes a list of record changes
and knows no key:

- `merge.check(&changes)` gives the steps, or the first key in conflict, and changes
  nothing. The rules are today's, word for word: a record the head did not change is
  taken whole; an appended one merges if the head and the proposal both kept the
  base's first `from` bytes; a compacted one merges if it was `upto` bytes in the base
  and the proposal and the head kept them; anything else is a conflict.
- `merge.apply(&changes, &steps)` makes the clones and grafts, and returns the changes
  as they landed: each grafted append's `from` set to the record's length in the head,
  the rest as given. A graft that falls inside a leaf is a conflict, as today.
- `merge.check_one(key, change)` is the same check for one key, for a model that
  holds different key ranges to different rules.
- `Change`, `encode_write_set`, `decode_write_set` and `WRITE_SET_ENTRY_BYTES` move
  here unchanged. The 25-byte entry format stays. Where the write set is stored is the
  model's choice, so `WRITE_SET` does not move here **(agreed)**: it becomes a key of
  the reference model (section 14).
- `write_write_set` moves here and takes the key it writes:
  `write_write_set(tree, key, &changes)`. It is for the tests and the load tool, which
  build proposals on a bare tree. A model writes its own write set through
  `Edit::put`.
- The test switch `DB_BREAK_APPEND_HEAD_CHECK` moves with `check`. The partition
  service's model test uses it to see that it notices a broken append merge.
- On the client, `model::changes(&tx)` turns the edit log into record changes, reading
  `base_len` for each append and compaction: what `Tx::send` does today.

The append merge is unchanged in every respect: only explicit appends count, a record
edited in any other way in the same transaction is `Replaced`, where the bytes land is
known only from the new head, and an append open while a compaction of its record
commits is a conflict.

## 9. The operation log

### The container

A model chooses a key for its log and an entry type:

```rust
pub trait Entry: Sized {
    fn encode(&self, out: &mut Vec<u8>);
    fn decode(bytes: &[u8]) -> Option<Self>;
}
```

The record is entries one after another, each `[length u32][bytes]`, little-endian.
The library does not look inside an entry. An entry's bytes are at most 64 KiB
(`MAX_LOG_ENTRY`) **(agreed)**: `push` refuses a longer one with the library's `EntryTooLong`,
inside `Error::Model`, and a stored length over the limit does not decode, so a bad
length cannot ask the replay for 4 GiB.

On the client, `Log<E>` belongs to one transaction:

- `push(&mut edit, &entry)` gathers encoded entries, up to 64 KiB, and writes each
  full run to the record. The first run replaces the record (`put`), and later runs
  are appended, which reads nothing already stored. So a long log is held by the tree,
  inside its memory budget, not in a list beside it.
- `finish(&mut edit)` writes what is gathered. If nothing was pushed it removes the
  record. A model calls it in every commit that has anything pending, so that an entry
  never carries the log of the commit before.

### Replay

In the merge, `model::replay(&mut merge, key, apply)` reads the proposal's log and
calls `apply(&mut merge, entry)` for each entry in order.

- It reads the log in pieces of up to 64 KiB, decodes them, lets the read go, and then
  applies them, so the borrow rule of section 7 is kept. An entry cut by the end of a
  piece is carried over and decoded with the next piece.
- `apply` is the model's. It makes the entry's change on the merged tree, or checks
  its assertion, with `merge.base()`, `merge.head()` and `merge.proposal()` in reach.
  It should call the same model code the client called, so that a constraint is
  written once: the client checked it against its base, and the merge checks it
  against the head.
- `apply` returns what to store in the merged log, as a `Replayed` **(agreed)**: `Keep` (the entry
  as given), `Replace(entry)` (another: a row id assigned in the merge, say) or `Drop`
  (an assertion need not be kept). So the library never compares two entries.
- A violation stops the replay and becomes the commit's rejection (section 10).
- The merged log is never held whole in memory **(agreed)**. While every entry comes back `Keep`,
  nothing is written. At the first that does not, the proposal's log record is taken
  by graft and cut at that entry's start (`take`, then `delete` to the end), and from
  there the entries to store are appended in runs, as on the client. If every entry
  came back `Keep`, the proposal's log record is taken by graft whole, as an unchanged
  write set is today. So each entry of the commit log holds the operations that turn
  the entry before it into it.
- A log that does not decode is a `Conflict` with no detail, as a write set that does
  not decode is today.

### On the head

A proposal built on the head is accepted before any replay. The transaction's own
checks ran against that same tree, so they hold. A model that trusts its clients less
may replay there too, on a tree reopened at the base, and answer `Merge`; the library
does not do this for it.

### The coverage rule

Off the head, every key the transaction edited must be one of:

1. the model's own metadata (its log, its write set), which the merge writes itself;
2. owned by the log: a record that replay rebuilds on the head, such as a directory's
   list;
3. declared as a record change, and merged by section 8, such as a file's contents.

A key that is none of these is dropped from the merged tree without an error.
`Tx::edits()` lists every edited key, so a model's commit takes that list, removes
the keys of kinds 1 and 2, and declares the rest. The library cannot tell whether a
key of kind 2 really has an entry that rebuilds it. That is the model's to get right,
and its tests must compare merged trees with a model of their own (section 16).

Three rules a model with a log keeps, which the library cannot check:

- **An action that relies on a record being empty or missing declares the record's
  key itself.** The edit log lists edits, not what a transaction relied on, and
  removing a missing record is no edit. Left undeclared, the action merges past
  another client's change to that record. The reference model's delete is the case
  (section 14, "Commit").

- **Keys handed out before the commit must not collide.** `createFile` returns a file
  before the merge runs. Two clients that take the next id from a counter record
  conflict on the counter. Random 128-bit keys, or keys derived from a path, need no
  renumbering in the merge.
- **An action must replay correctly on a tree the client did not see.** "Subtract 10"
  replays; "set to 90", computed from a read of 100, overwrites a concurrent change.
  Where an action cannot be made relative, the model logs an assertion beside it.

### Cost

Replay runs on the primary's worker, which evaluates one commit at a time, and a job
that runs past `evaluate_timeout` (30 seconds) answers `Failed`. The client sees
`Unavailable`, which the partition client sends again, so the commit ends `InDoubt`
after `commit_timeout`, and resuming it does the same. That lasts until the base has
been out of date for `max_base_age` (an hour), when the commit is rejected as
`BaseTooOld`: the primary keeps no `Unavailable` as a final answer, so each resend
runs its checks again (read from `partition.rs` and `partition/replicate.rs`, not
run). Until then the client may not redo the changes, and each try holds the
partition's one worker for up to `evaluate_timeout`. A log too long to replay in that
time can be committed only on the head, where nothing is replayed. The library sets no
limit on a log's length **(agreed)**: a limit is left for later (section 20).

## 10. Failures and rejections

`Outcome::Failed` reaches the client as `Unavailable`, which `PartitionClient` sends
again. So:

| What happened in the merge | The function returns | The client sees |
| --- | --- | --- |
| A block could not be read or written | `Err(BTreeError)` | The commit sent again; `InDoubt` after `commit_timeout` |
| A violation, a conflict, a log or write set that does not decode | `Ok(Decision::Reject(Conflict(detail)))` | `Error::Rejected` with the detail and the new head |

Anything that would give the same answer every time must be a rejection.

The shared interface returns `magoi::Error`, and `evaluate` returns `BTreeError`. The
library's `Stop` joins them, by a rule that is **(agreed)**: only a block store
failure is a failure.

- `Stop::Failed(BTreeError)`, from `Error::Tree(BTreeError::Store(_))` only: the
  block store failed, and another try may not.
- `Stop::Violation(detail)`, which a model makes from its own error. Four more
  things become a violation with no detail, never a failure, for the reason above:
  - every other `BTreeError` (`OutOfBounds`, `TooLarge`, `Corrupt`, `InvalidConfig`).
    A replayed edit that is out of bounds on the head is out of bounds every time.
    This changes one answer: a `Corrupt` in the `records` merge is `Unavailable`
    today;
  - an `Error::Model` that the model did not map itself;
  - any other `magoi::Error`, none of which can arise on the worker;
  - **(agreed)** a `collections::Error` that is not `Magoi`: `Malformed`, `EntryTooLong`,
    `ReservedByte`, `OutOfRange`, `NotAnEntry` and `Overflow`. A record that is
    malformed on the head is malformed every time. A `collections::Error::Magoi` is
    judged by the `magoi::Error` inside it, so a block store failure under a
    collection's call is still a failure. `Stop` has a `From<collections::Error>` for
    this, the one place the library names `collections`.
- `Stop::into_decision` turns a `Result<Decision, Stop>` into what `evaluate` returns.

The detail is the model's to encode, within `MAX_DETAIL` (1,024 bytes). A verdict
with a longer one does not decode (`wire/partition.rs`), so the worker would seem
silent. `Stop::into_decision` therefore turns a detail over the limit into a
violation with no detail **(agreed)**, and a debug assertion fails. It does not cut the detail
short, since a cut one could decode as another. The record-level merge keeps today's
detail: the record's key, 16 bytes little-endian.

`Error::Model(Box<dyn Error + Send + Sync>)` **(agreed)** is how a model's own refusal (a reserved
key, a name that exists) passes through an `Edit` call on either side. `magoi` never
makes one and never looks inside one.

## 11. Retry

Nothing below the model runs a transaction again **(decided)**. The library has what
`transact` was made of, for a model that chooses to:

- `Backoff { max_attempts, first, max }`, with today's defaults: 10 attempts, waits
  bounded from 2 ms to 250 ms.
- `backoff.wait(&partition, attempt)`: a random wait up to a bound that doubles with
  each attempt, made through `Partition::pause_up_to`.
- `model::worth_another_attempt(&reason)`: `Stale`, `Conflict` and `BaseTooOld`.

A model writes its own loop with these, or does not. The reference model has none
**(decided)**: a rejected commit goes back to its client as it is. You said that
later models may run commit loops inside themselves, which is what these parts are
kept for.

## 12. System keys

`SYSTEM_KEYS` (the top 65,536 keys) and `is_system_key` move to the library as a
shared representation **(decided)**: a range a model may reserve for its metadata, so
that tools reading several types can tell data from metadata. No layer below the
model enforces it, and a model may lay out its keys otherwise.

## 13. A model, and the registry

A model is three things:

1. **A type string**, such as `"named"`.
2. **A merge function**, registered under that string on every partition server.
3. **A handle**: `begin(&partition)` checks `partition.kind()` and refuses another
   type, then wraps a tree transaction, which the client never sees. Its `commit`
   writes the model's metadata and commits.

```rust
pub trait Model {
    const KIND: &'static str;
    fn merge_function<S: BlockStore>() -> Box<dyn MergeFunction<S>>;
}
```

`model::register::<M>(&mut registry)` registers a model **(agreed)**. It is a function of the
library, which calls today's `Registry::register(kind, factory)`: `Model` lives above
`partition`, so a method of `Registry` could not name it. Handles differ too much
between models to be part of the trait.

`partition` must not name a model either, so `Registry::new()` becomes the empty
registry, and `Registry::empty()`, which only `new()` calls today, goes.
`model::registry()` gives a registry with every model this crate has. `test_support`,
the load tool and the tests that make a registry themselves (section 3) call
`model::registry()` where they need the reference model's function.
`LocalConfig::default()` in `magoi` cannot
(a lower module would name a higher one), so its registry is empty **(agreed)**, and an application
passes `LocalConfig { registry: model::registry(), ..Default::default() }`. A server
without a type's function gives it `HeadOnly`: every commit off the head is `Stale`,
and nothing is merged wrongly.

## 14. The reference model: `named`

`db::model::named`, the type `"named"`: records by key, as `records` has them today,
and a catalog of names over them. It is the only model in the library, and `records`
is retired **(decided)**: its type string, its registry entry and its name in the
client API go, and nothing reads a partition of the old type (`CLAUDE.md`,
"Project").

Its shape, keyed records plus names, is **(agreed)** (assumption 10).

It keeps every feature of `records`, and adds the least that uses the rest of the
library: a name can be created once and deleted once, the constraint of your
directory example. So one type shows record-level merges, the append graft, the
operation log, a replay, a violation and an assertion.

```rust
let mut tx = named::begin(&partition)?;
let file = tx.create("/user/bob/hello.txt")?;
tx.append(file, b"Hello!")?;
tx.commit()?;
```

### Records by key

- **`named::begin(&partition)`** gives `named::Tx<C>`: `len`, `get`, `put`, `remove`,
  `insert`, `delete`, `append`, `compact`, `appender`, `record`, `record_mut`, `keys`,
  `base`, `commit`. It refuses an edit of a system key with its own error, inside
  `Error::Model`, and its `keys` leaves system keys out. It is a `Snapshot` and an
  `Edit`.
- **A record needs no name.** Any key outside the system range can be edited, as
  today, so collections and code that chooses its own keys work as they do now.
- **`named::view(&partition)`** and **`view_at`** give `named::View<C>`, a
  `magoi::View` whose `keys` leaves system keys out, with `lookup` and `names`.
- **No `transact`** **(decided)**. `commit` returns the rejection with the new head,
  and the client decides what to do. A client that wants a loop writes one with
  section 11's parts.

### Names

| Call | What it does | Log entry |
| --- | --- | --- |
| `create(name)` | Refused as `Exists` if the name is in the catalog. Otherwise adds it and returns its key | `Create { name }` |
| `open(name)` | Returns the name's key, or refuses as `Missing` | `Open { name }`, an assertion: the transaction relies on the name |
| `lookup(name)` | Returns the name's key, if the name is in the catalog | none |
| `delete(name)` | Refused as `Missing` if the name is not in the catalog. Otherwise removes the name and its record | `Delete { name }` |
| `names(from)` | The names in order, from `from` on | none |

- **The catalog** is one record **(agreed)**: a `CollatedStringSet<Bytewise>` of the names, kept
  with the collections' own calls on both sides. It stores no key beside a name. A
  name's key is always its hash (`named::key_of(name)`), so a stored key could never
  differ from it, and a check on it could never fire. A name is a `&str` of at most
  1,023 bytes, which the model sets as the set's entry limit, so that a violation's
  detail fits `MAX_DETAIL`.
- **`open` logs an assertion and `lookup` logs nothing** **(agreed)**, so the client
  chooses which names a transaction relies on.
- **A name's key is a 128-bit hash of the name** **(agreed)**, moved off the system
  range. It is
  not random: a client set's generator is seeded with its address, so it gives the
  same numbers in every run. A key from the name needs no coordination between
  clients and no renumbering in the merge. `create` refuses a name whose key already
  holds a record. Two names whose keys collide while both records are empty are not
  told apart, which at 128 bits the plan does not provide for.
- **The hash is FNV-1a at 128 bits** **(agreed)**, written in the model: the crate has no
  dependencies, and the standard library's hasher gives 64 bits and may change
  between releases. It starts from the offset basis
  `0x6c62272e07bb014262b821756295c58d`, and for each byte of the name takes an
  exclusive-or with the byte, then a wrapping multiply by the prime
  `2^88 + 2^8 + 0x3b`. A result in the system range has its top bit cleared. Stored
  keys depend on it, so a test pins the keys of a few names: `"a"` hashes to
  `0xd228cb696f1a8caf78912b704e4a8964`. Both constants were checked for this plan by
  computing the offset basis from its definition (FNV-0 of the 32 bytes
  `chongo <Landon Curt Noll> /\../\` with that prime). FNV is not built to resist
  names chosen to collide, so the 128 bits guard against accident only.
- **The system keys it uses**: the write set at `u128::MAX` (`named::WRITE_SET`), as
  now, the log at `u128::MAX - 1` and the catalog at `u128::MAX - 2`.
- **Errors** **(agreed)**. Every call of the handle returns `magoi::Error`, so that the handle is
  an `Edit` and the collections run on it. The model's own refusals are a
  `named::Error` inside `Error::Model`, which a client reaches by downcast:
  `SystemKey(key)`, `Exists(name)`, `Missing(name)`, `NameTooLong { len, limit }`, and
  `Catalog(collections::Error)` for a catalog that does not read as a set of names. A
  `collections::Error::Magoi` from the catalog is returned as the `magoi::Error`
  inside it.

### Commit

If nothing is pending, return the base. Otherwise: `log.finish`; take
`model::changes(&tx)` without the three metadata keys (the catalog is owned by the
log, section 9's kind 2); add `Replaced` for the key of every name the transaction
deleted; write the write set; commit the tree transaction.

**A delete declares its record's key** **(agreed)**. `delete` removes the name's record with a
`put` of no bytes, and removing a missing record notes nothing in the edit log
(`Tx::put`). If the record was empty in the base, nothing would then say that the
delete relied on it. Another client's append to it, committed first, would stay in
the merged tree with no name, and `create` would refuse that name from then on, since
its key holds a record. So the handle keeps the key of each name it deleted, 16 bytes
each, and the commit declares each as `Replaced`, whatever the edit log holds for it:
`encode_write_set` already writes a key given twice with two kinds as `Replaced`. The
record-level check then does the work in the merge. A record the head did not change
is taken from the proposal, and one it changed is the record's conflict. The same
declaration covers a name deleted and created again in one transaction, which would
otherwise take in the other client's bytes.

### The merge function

1. Read the write set from the proposal. One that does not decode is a conflict with
   no detail, and one that names a system key is a conflict with that key. The log is
   not read here: on the head nothing is replayed (section 9), so a log that does not
   decode is found in step 3, where it is a conflict with no detail.
2. On the head: `Accept`.
3. Replay the log on the catalog of the merged tree, before the record changes are
   checked, so that a violation, which names what went wrong, is reported ahead of a
   record's conflict:
   - `Create`: a violation if the name is there, or its key holds a record in the
     head, unless an earlier `Delete` of this log removed that key (a transaction may
     delete a name and create it again, and the record's removal reaches the merged
     tree only in step 5). Otherwise insert it.
   - `Delete`: a violation if the name is missing. Otherwise remove it. Its record is
     guarded by the write set, which names the record's key (see "Commit").
   - `Open`: a violation if the name is missing. It is dropped from the stored log.
4. `check` the record changes. It reads the base, the head and the proposal, not the
   merged tree, so the replay before it changes nothing it sees.
5. `apply` the record changes, and store the write set: by graft from the proposal if
   no append was grafted, written again otherwise. The log is stored as section 9's
   replay leaves it: by graft from the proposal if every entry was kept, and cut and
   appended to otherwise. The graft also clears a log the head holds when the
   proposal has none, since `clone_record` removes a record its source lacks. The
   merged tree starts as the head, so without this the entry would carry the log of
   the commit before.
6. `Merge`.

A violation's detail is `[kind u8][name]`, at most 1,024 bytes, which is
`MAX_DETAIL`.

The merge function is larger than today's `Records`: about fifty lines against
twenty, with the replay. Keyed records alone would be the simpler function
(assumption 10).

A proposal with no log is merged exactly by today's `records` rules, so the tests
that build write sets by hand keep their expectations.

### What two clients see

Both start from the same base, and A commits first.

| A | B | B's commit |
| --- | --- | --- |
| creates `x` | creates `y` | Merged: both names are there |
| creates `x` | creates `x` | Rejected: `x` exists |
| deletes `x` | deletes `x` | Rejected: `x` is missing |
| deletes `x` | opens `x` and appends to it | Rejected: `x` is missing, by the `Open` assertion. Without it, an append to an empty record would merge and leave a record with no name |
| changes `x`'s record | deletes `x` | Rejected: the record's conflict |
| appends to `x`'s record, which was empty | deletes `x` | Rejected: the record's conflict. The delete removed nothing, and declared the key all the same |
| appends to `x`'s record | deletes `x` and creates it again | Rejected: the record's conflict |
| appends to `x`'s record | appends to `x`'s record | Merged: both appends, in commit order |
| changes a record with no name | creates `x` | Merged |
| changes a record with no name | deletes `x` and creates it again | Merged |

## 15. Collections

`db::collections` takes every read through `Snapshot` today, and every edit through
`&mut Tx<C>`. Edits change to `&mut impl Edit`. The classes then run on a model's
handle, on a bare tree transaction, and on a `Merge`. So a model can keep a directory
as a `SortedMap` and replay an insert into it with the same call the client made. The
reference model does so with its catalog (section 14).

Their one use of `RecordMut` (an overwrite) becomes `Edit::overwrite`.

## 16. Tests

### Tests that must pass unchanged

- Both simulator baselines (`runs_match_the_recorded_baseline`,
  `a_cluster_run_matches_the_recorded_baseline`). No service or wire message changes,
  and neither test creates a partition.
- The B-tree's and the block services' tests.
- `partition_tests`, the model test included, but for where they import the write
  set's functions from and how they get a registry.

### Tests I expect to move or change

None is weakened. Each moves with the behaviour it tests.

| Tests | Change | Why |
| --- | --- | --- |
| `magoi/tests/transact.rs` | Move to the library's tests, as tests of the backoff parts: the loop they drive is written in the tests' support, from `Backoff::wait` and `worth_another_attempt`. A test of something only `transact` did (the one resume of a commit in doubt) tests that loop, or goes if the loop does not do it; the step's report names each | Nothing in the library runs a loop |
| System-key refusals in `magoi/tests/edits.rs` and `handles.rs`, and the `put_system` tests | The refusals move to the reference model's tests; in `magoi` they become tests that any key can be edited | The rule is the model's; `put_system` is gone |
| Tests of the write set a transaction writes (`noted`, `the_write_set_holds_exactly_the_keys_edited`, the merges in `magoi/tests/appends.rs`) | Split: the kinds stay in `magoi` as tests of `Tx::edits()`; the stored write set and the merges move to the reference model's tests, where the write set holds the keys edited and the key of each name deleted | The write set is the model's |
| `Records` cases in `partition/merge/tests.rs` | Move to the library's and the model's tests | The code moved |
| Collections' counts of what an overwrite opens and reads | The expected counts may change | It no longer opens a `RecordMut` |
| `collections/tests/` (`queue`, `delimited`, `sorted`, `strings`, `shapes`, `together`) | Run on the reference model's handle: `named::begin` for `Partition::begin`, and a begin and a commit, or the tests' own loop, for `transact`. What they assert stays | They use `RECORDS` or `transact` |
| `magoi/tests/local.rs`, `basics.rs`, `views.rs` | Where a test needs no merge it uses a type with no model (`PLAIN`); where it needs one it goes through the reference model's handle. `local.rs` passes `model::registry()` in its config, from build step 3 | They create `records` partitions, and `local.rs` relies on the default registry |
| `partition_tests/` (`merges`, `model`, `support`, `local`, `bases`, `crashes`, `servers`, `by_hand`) | The type string, and imports: `Change` and the write set's functions from `db::model`, `WRITE_SET` from `db::model::named`, and `write_write_set` given that key. Their expectations stay, since a proposal with no log is merged by today's rules | The code moved, and `records` is retired |
| The doc test in `magoi.rs` | Rewritten on the reference model | It uses `RECORDS` and `transact` |
| Tests below the models that pass the string `"records"`: `lookup/tests/partitions.rs`, `partition/log/tests.rs`, `wire/message/tests.rs`, the tests in `lookup/journal.rs`, and one line of `partition_tests/commits.rs` | None | Those layers give a type string no meaning, so it is any string there |

The table comes from a search for the names that move, not from reading each test.
The build names each test whose expectation changes in its step's report.

### New tests

- **The gate** (build step 1): one generic function, a read followed by an edit
  followed by a read, compiled once and run on a `Tx`, on a `View` (reads only), and
  on a `Merge` over a tree in a `MemoryBlockStore`.
- **The edit log**: every edit path of `Tx`, `RecordMut` and `Appender` against the
  kinds expected, failures included.
- **Record-level merges** on trees built by hand, through `Merge`: today's cases.
- **The log container**: entries round trip; a log longer than one run; a commit that
  pushes nothing removes the record; a record that does not decode; an entry over
  `MAX_LOG_ENTRY` is refused, and a stored length over it does not decode.
- **Names in the reference model**, on a `SimCluster`: every row of section 14's
  two-client table, each violation's detail, and the stored log of a merged entry
  (its `Open` entries dropped). The delete of a name whose record was empty in the
  base is run in both orders against another client's append to that record. The keys
  of a few names are pinned, and a name of 1,023 bytes gives a detail of `MAX_DETAIL`.
- **A model test** of the reference model: several clients create, delete, open and
  append at random, checked against a map in memory, and each entry's log replayed on
  the catalog of the entry before must give that entry's catalog.
- **The coverage rule**: a transaction that creates a name and appends to its record
  merges with both intact, beside another client's create.
- **The client and the replay agree**: for transactions of random steps, replaying a
  proposal's log on its own base is accepted and gives the proposal's catalog. This
  catches a rule the client applies and the replay does not, or the reverse.
- **No stale log**: a merged commit that logged nothing leaves an entry with no log
  record, although the head had one.
- **The replay's own paths**, with an entry type made for the test, since the
  reference model does not take them all: an entry that `apply` rewrites is stored
  rewritten, with the entries before it as the proposal had them; a log longer than
  one piece is read in pieces; and an entry cut by the end of a piece is decoded
  whole.
- **Failures**: a violation is `Rejected` and never sent again; a replayed edit that
  is out of bounds on the head is `Rejected` too; a catalog that is malformed on the
  head is `Rejected`; a detail over `MAX_DETAIL` is `Rejected` with no detail; a
  failed block read in a replay is `Unavailable`, also when it happens under a
  collection's call.

### Checking the tests

Each of these, made on purpose, must fail a test: `finish` not clearing an empty log;
the replay applying entries out of order; a violation returned as an error; `check`
changing the tree; the reference model leaving a key out of its write set; the
reference model's commit not declaring a deleted name's key; the edit log missing an
edit made through a `RecordMut`.

## 17. What the library does not do

- It does not decide what an entry means, whether it is an action or an assertion, or
  which reads a model logs.
- It does not merge inside a record, appends apart.
- It does not check the coverage rule.
- It does not limit a log's length.
- It does not validate a proposal built on the head.
- It does not give `RecordMut` or `Appender` to the merge side.

## 18. Files

| File | Change |
| --- | --- |
| new `src/model.rs` | the library's root: `Model`, `register`, `registry()`, `SYSTEM_KEYS`, `is_system_key` |
| new `src/model/merge.rs` | `Merge`, `At`, `Change`, `check` (with the `DB_BREAK_APPEND_HEAD_CHECK` switch), `apply`, `check_one`, `Stop` |
| new `src/model/write_set.rs` | the codec, `write_write_set` with its key, `changes(&tx)` |
| new `src/model/log.rs` | `Entry`, `Log`, `replay`, `Replayed`, `MAX_LOG_ENTRY`, `EntryTooLong` |
| new `src/model/retry.rs` | `Backoff`, `worth_another_attempt` |
| new `src/model/named.rs` | the reference model: its merge function, `Tx`, `View`, `begin`, `view`, the names, `key_of` and the hash, `Error`, and its three system keys, `WRITE_SET` among them |
| new `src/model/tests.rs`, `src/model/tests/` | the library's and the reference model's tests |
| `src/partition/merge.rs`, `src/partition.rs` | lose `Records`, `Change`, the codec, `write_write_set`, the test switch's use and the key constants; `Registry::new()` empty, `Registry::empty()` gone |
| `src/magoi.rs` | `Snapshot` over the store, `Edit`, `pause_up_to`; lose `transact`, the three settings, `check_key` and three re-exports |
| `src/magoi/tx.rs` | the edit log, `has_pending`, `base_len`, `Edit`; lose the write set, the key checks and `put_system` |
| `src/magoi/record.rs`, `src/magoi/view.rs` | `Record` and `Keys` over the store; no key checks; `Keys` at a version |
| `src/magoi/error.rs` | `Model` in, `SystemKey` out |
| `src/magoi/local.rs` | the empty default registry |
| `src/collections/` | edits through `Edit` |
| `src/test_support.rs`, `src/partition_tests/`, `src/bin/load/` | `model::registry()`, the type string `named` (the load tool's `commits` scenario creates a `RECORDS` partition and writes a write set by hand), the write set's functions from `db::model`, and the switch's comment in `test_support` |
| `docs/client/`, `.claude/rules/`, `CLAUDE.md`, `docs/handoff.md` | build step 6 |

No wire message is added, and nothing a service stores changes format. What a
partition's tree holds does change: the type string is `named`, and the log and the
catalog are new records.

## 19. Build order

Each step ends with `cargo test`, `cargo clippy --all-targets -- -D warnings` and
`cargo fmt --check` passing, and with a report. Step 1 is a gate and waits for your
answer.

1. **The shared interface.** `Snapshot` over the store, `Record` and `Keys` over the
   store, `Edit` with its implementation for `Tx`, and `model::Merge` and `At` with
   their implementations. Collections change only as far as they must to compile.
   Nothing behaves differently. **Gate:** the gate test of section 16 compiles as one
   function and passes. If the borrow rule of section 7 makes model code awkward to
   write, stop and say what it took.
2. **Collections on `Edit`.** Every edit through `&mut impl Edit`, `overwrite` as a
   call, and their tests also run one class on a `Merge`.
3. **Record-level merges in the library.** `model/merge.rs` and the codec of
   `model/write_set.rs`, the `Records` function rebuilt on them in `model/named.rs`
   as the start of the reference model, the key constants and the test switch moved,
   `model::register`, and every caller moved. `RECORDS` and the string `"records"` go
   in this step, for the type `"named"`: a proposal with no log is merged as before.
   The tests below the models that pass `"records"` as any string keep it (section
   16). The registry's default changes in this step, so `test_support`, the load
   tool, `magoi/tests/local.rs` and the tests that make a registry themselves take
   `model::registry()` here. `magoi::Tx` still writes the write set, and imports the
   codec from `model` and the key from `named` until step 4.
4. **The cut.** The edit log, `has_pending`, `base_len`, `pause_up_to` and
   `Error::Model`; `model::changes(&tx)`, which needs the edit log; `named::Tx`,
   `View`, `begin` and `view`; `Backoff`.
   Then `magoi` loses the write set, the key checks, `put_system`, `transact` and its
   settings, and `Keys` yields every key. The tests move as section 16 says.
5. **The operation log and the names.** `model/log.rs`, `replay` and `Stop`; then the
   reference model's catalog, the hash, `create`, `open`, `lookup`, `delete` and
   `names`, the declaration of each deleted name's key at commit, the replay in its
   merge function, and their tests with the model test. Run section 16's checks of
   the tests.
6. **Tidy-up.**
   - The client guide, each changed snippet compiled and run as `CLAUDE.md` says:
     `introduction.md` on the reference model's handle; `transactions.md` with its
     section on `transact` replaced by how a client or a model writes a loop from the
     backoff parts; `merge-functions.md` rewritten around writing a model
     with the library, with `named` as its worked example (its `InsertOnly` example
     uses `put_system`); `collections.md` on `Edit`. Every mention of `records` as a
     type goes.
   - `CLAUDE.md`: "Two kinds of work" gains writing a data model, and the guide's
     table of what to update, the defaults it quotes, and "Plans not built yet".
   - A new `.claude/rules/model.md`, and the `magoi`, `partition` and `collections`
     rules files.
   - `docs/handoff.md`: the item.
   - The load tool's `all` run once on the development PC, as a smoke test.

## 20. Later

Not part of this plan:

- **A file system model** (directories, metadata, renames) and **a table model**, the
  two this layer is for. Whether they join the library or live outside it is yours to
  say when they are planned: you do not want many partition types in the library.
- **A limit on a log's length**, checked on the client at commit, so that a
  transaction too long to replay fails early.
- **`RecordMut` and `Appender` over `Edit`**, for a model that streams in its merge.
- **A merge of the entries of one sorted record**, three ways, as library code, if
  several models turn out to write the same one.
- **Validation on the head**, for models that do not trust their clients.
- **A true system key**, known to every layer, if one is found to be needed. You
  raised it as a possibility, not as something to build now.
- **A transaction that survives a rejection**, rebased on the new head.

## Assumptions to confirm

**Your answers.** On 20 November 2026 you chose "records plus names" for the
reference model (10), over keyed records alone with the log exercised only in the
tests. The same day you answered the rest, asked as questions:

- **Accepted as written:** 2, 4 to 9 and 11 to 16.
- **Accepted with a condition (1):** the edit log is kept "only if it's stored in
  memory for the commit function to process". The plan had it in memory only; section
  5 now states it as the condition.
- **Changed (3):** "No loop in the reference implementation, but future data models
  may want to support commit loops internally." `named::transact` is out of the plan,
  and the library keeps the backoff parts (sections 11 and 14).

Each is marked **(agreed)** or **(decided)** where the plan states it. The list below
is as it was put to you, but for number 3. The first four bear on something you
decided.

1. **The tree transaction keeps an edit log** (section 5): each edited key with
   whether it was appended to, compacted or otherwise changed, for every transaction.
   I read "no knowledge of key space or organisation type" as allowing it, since it
   records tree calls. The other choice is no log at all, and every model wrapping
   every handle it gives out.
2. **The system-key range stays in the library, enforced by no lower layer**
   (section 12), and `Keys` on a tree transaction yields every key.
3. **The reference model has no retry loop** **(decided)** (sections 11 and 14). I
   had proposed `named::transact`, a loop written in the model from the library's
   parts; you chose no loop in the reference model, with the parts kept for later
   models that run commit loops inside themselves.
4. **`Partition::begin` stays public** (section 5), so a model can be written outside
   the crate. An application can therefore still reach a tree transaction; the guide
   tells it not to.
5. **`Snapshot` and `Edit` live in `magoi`, over the block store** (section 6), and
   `Record<'_, C>` becomes `Record<'_, S>` in every signature that names it.
6. **`RecordMut` and `Appender` stay client-only** (section 6).
7. **A model's own error travels as `Error::Model`** (section 10), a boxed error that
   `magoi` never inspects. The other choice is an associated error type on `Edit`,
   which makes collections generic over it.
8. **In a merge, only a block store failure is a failure** (section 10). Every other
   tree error, and a model error the model did not map, is a violation with no
   detail. A `Corrupt` in the `records` merge therefore answers `Conflict` where it
   answers `Unavailable` today.
9. **`LocalConfig::default()` has an empty registry** (section 13), and an
   application names `model::registry()`. The other choice lets `magoi/local.rs` call
   up into `model` for its default, which is easier to use and breaks the layering in
   one line.
10. **The one reference model is `records` plus a catalog of names** **(agreed)**
    (section 14), so
    that a single type has every feature of `records` and also uses the operation
    log, a replay, a violation and an assertion. The other choice is a reference
    model of keyed records alone, with the log exercised by a model that exists only
    in the tests. That also leaves one type in the library, with a merge function of
    about twenty lines where this one is about fifty, which is nearer the "fairly
    simple merge function" you first asked for. The guide would then have no worked
    example of a log.
11. **A name's key is a hash of the name** (section 14), not a random number and not
    a counter.
12. **`open` logs an assertion and `lookup` logs nothing** (section 14), so the
    client chooses which names a transaction relies on.
13. **Collections become tools for model authors** (section 15) as well as for
    clients of the reference model.
14. **A proposal on the head is accepted without replay** (section 9).
15. **The guide keeps its four files**, with `merge-functions.md` rewritten around
    writing a model.
16. **Names**: `db::model`, `Merge`, `At`, `Edit`, `EditKind`, `Entry`, `Log`,
    `replay`, `Stop`, `Backoff`, `Model`, and `named` for the reference model and its
    type string.

### From the review

A second reader checked the plan against the code on 20 November 2026, and you asked
for the plan to be revised for what was found. Assumptions 1 to 16 above stand as you
answered them.

**Confirmed as written:**

- `src/btree.rs` needs no change: `cursor_at`, `next_key_after_at`, `clone_suffix`,
  and `clone_record` removing a record its source lacks, are there.
- `Record` holds only a tree and a cursor.
- The worker's rules of section 7.
- `Failed` reaches the client as `Unavailable`, which is sent again.
- The edit log's rules are `Noted`'s.
- Collections use a `RecordMut` in one place, the overwrite.
- Neither simulator baseline creates a partition.

**Corrected, with no choice to make:**

- Section 3 lists every caller of `Registry::new()` and of `write_write_set`, and the
  test switch `DB_BREAK_APPEND_HEAD_CHECK`, which the plan had left out of what moves.
- Section 4 shows where `collections` sits.
- Section 9's "Cost" says how long a commit with a log too long to replay stays in
  doubt.
- Section 16 names the tests below the models that keep the string `"records"`.
- Section 18 says that the load tool's `commits` scenario takes the new type string,
  and what does change in a partition's tree, where the plan said that no stored
  format changes.

**Changed or filled in.** Each was my choice. You accepted all eleven as written on
20 November 2026, and each is marked **(agreed)** where the plan states it. On 27,
that leaves the limit on a log's length in "Later":

17. **A delete declares its record's key as `Replaced`, even when it removed
    nothing** (section 14, "Commit"). As first written, a delete of a name whose
    record was empty in the base merged past another client's append to that record,
    and left a record with no name, whose name could not be created again. The other
    choice is for the `Delete` replay to require `merge.unchanged(key)`, which
    reports the name where this reports the record's key.
18. **The catalog is a set of names, with no stored key** (section 14). The plan had
    a map from the name to its key. With the key always the name's hash, the stored
    key could not differ and the checks on it could not fire. The log's entries lose
    their `key` field, and a name may be 1,023 bytes where it was 1,004. The other
    choice keeps the map, for a later model in which a name can point at a key that
    is not its hash (a rename).
19. **The hash is FNV-1a at 128 bits** (section 14), which is a few lines with no
    dependency. It does not resist names chosen to collide. The other choice is a
    keyed or cryptographic hash written by hand, which is far more code.
20. **A model is registered by `model::register::<M>(&mut registry)`** (section 13),
    not by `Registry::add::<M>()`, which had `partition` naming `Model` above it.
    `Registry::new()` is the empty registry and `Registry::empty()` goes.
21. **Every call of the reference model returns `magoi::Error`**, with a
    `named::Error` inside `Error::Model` (section 14, "Errors"). The other choice is
    an error type of the model's own on `create`, `open`, `delete` and `lookup`,
    which a client matches on without a downcast, and two error types on one handle.
22. **In a merge, a collection's error is a violation**, unless a block store failure
    is inside it (section 10). This follows assumption 8's rule.
23. **`WRITE_SET` is the reference model's, and `write_write_set` takes the key it
    writes** (sections 8 and 14). The plan had the key's place as the model's choice
    in one section and imported from the library in another.
24. **The log's details** (section 9): an entry is at most 64 KiB; `apply` answers
    with `Replayed` (`Keep`, `Replace`, `Drop`); and a rewritten log is made from the
    proposal's by a graft, a cut and appends, so it is never held whole in memory.
25. **A detail over `MAX_DETAIL` becomes a violation with no detail** (section 10),
    with a debug assertion. The other choices are to cut it short, which could then
    decode as another detail, or to fail the commit, which the client would send
    again.
26. **`Edit::overwrite` never extends a record** (section 6): bytes past the end are
    `OutOfBounds`.
27. **A log's length stays unlimited in this plan** (sections 9 and 20). The review
    suggested moving the client-side limit from "Later" into build step 5, because a
    commit with a log too long to replay is in doubt for up to `max_base_age`, and
    each try holds the partition's worker for up to `evaluate_timeout`. I left it in
    "Later", since moving it changes what the plan builds.

## Implementation notes

### Step 1: the shared interface

Built on 20 November 2026, against `93b3731`. `cargo test` (477 tests and 4 doc
tests, both simulator baselines among them), `cargo clippy --all-targets -- -D
warnings` and `cargo fmt --check` pass. Nothing behaves differently: `Tx` keeps its
write set, its key checks, `put_system` and `transact`, and `Keys` still ends at the
first system key, on every side.

**What was built.**

- `magoi::Snapshot` over the block store: `type Store: BlockStore`, `record`, `len`
  (provided, by opening a `Record`; every implementation gives its own, one walk) and
  `keys`. `magoi::Edit: Snapshot` with the six calls of section 6.
- `Tx` implements both through its own calls, so its rules hold: system keys refused,
  edits noted in a `records` partition. `Tx::overwrite` is new as a call:
  `BTree::replace` of `bytes.len()` bytes, `OutOfBounds` past the end, noted as
  replaced (after an append too), still noted when it fails, and nothing noted for no
  bytes; a system key is refused. `magoi/tests/edits.rs` tests each of these
  (`an_overwrite_is_an_ordinary_change`, and `overwrite` in
  `system_keys_are_refused_by_every_edit`). `View` implements `Snapshot`.
- `Record<'a, S>` and `Keys<'a, S>` over the store. `Record::open_at` reads a stored
  version through `BTree::cursor_at`, and `Keys::new` takes the version it reads
  (`None` for the working tree), stepping with `next_key_after_at`. Both are
  `pub(crate)`, for the library.
- `db::model` (`src/model.rs`, `src/model/merge.rs`): `Merge::new(job, tree)`, with
  `job`, `base`, `head`, `proposal` and `tree`. `Merge` is a `Snapshot` (the merged
  tree so far) and an `Edit` with no key rules. `At` is a `Snapshot` of one stored
  version.
- Collections, as far as they must change to compile: `Reader`, `Entries`,
  `FixedIter` and `StringEntries` are generic over the store (`B: BlockStore`) in
  place of the connector, and `S::Connector` became `S::Store`. Their edits still take
  `&mut Tx<C>`, and their overwrite still goes through a `RecordMut`: both are step 2.
  The tests' bounds `Snapshot<Connector = Sim>` became `Snapshot<Store = Store<Sim>>`.
  No test's expectation changed; two tests were added beside the gate's, above.

**Where the code departs from the plan, or fills in what it leaves open.**

- `magoi::Store<C>`, the alias `ClusterBlockStore<C::Endpoint>`, was private and is
  public: it is the `Store` of `Tx<C>` and `View<C>`, and names the type in
  `Record<'_, Store<C>>`.
- `magoi` re-exports `BlockStore`, so that the collections, which use nothing below
  `magoi`, can bound a store.
- `Record`, `Keys`, `Entries`, `FixedIter` and `StringEntries` lose their default type
  parameter (`= LocalConnector`). A default would have had to name
  `ClusterBlockStore<LocalEndpoint>`, and nothing in the source or the guide wrote
  these types without it.
- `Merge::job()` and `At::snapshot()`, which the plan does not name. `unchanged`,
  `same_prefix`, `take` and `graft` wait for step 3, where `check` and `apply` use
  them. Section 7 leaves open which two versions `same_prefix(key, len)` compares;
  step 3 will settle it from `check`'s two uses (the base with the head, and the base
  with the proposal).
- `At` has its own `record`, `len` and `keys`, the `Snapshot` calls with results that
  borrow the `Merge` for the `At`'s whole lifetime rather than the `At` itself (see
  below). The trait's calls go through them.
- The client guide's section 4 gained `Tx::overwrite`, `Snapshot`'s `len` and `keys`,
  and `Edit`, as `CLAUDE.md` asks of a changed public call; its `Snapshot` snippet was
  run again, unchanged, on a `Magoi::local` system. The `magoi` and `collections`
  rules files say what changed. The rest of the guide, `.claude/rules/model.md` and the
  rest of `CLAUDE.md` wait for step 6.

**The gate** (`src/model/tests/gate.rs`). `gate<E: Edit>` reads a record with the
three calls of `Snapshot`, makes one edit of each of the six kinds (an overwrite past
the end must be `OutOfBounds`), and reads again. The one function runs on a `Tx` in a
`PLAIN` partition on a `SimCluster`, and on a `Merge` over a `MemoryBlockStore` tree
reopened at a head that differs from the base and the proposal; its read half runs on
a `View` before the commit and after it, and on the view opened before, which must
still read its own version. After the merge's edits, `merge.base()`, `merge.head()`
and `merge.proposal()` must each still read their stored version: the bytes, the keys,
and lengths that differ from the merged tree's (a record only the merge made, one
only the head has). A system record in the head is there to read but outside `keys`,
on the head and on the merged tree. Both tests pass, and each of three wrong forms,
made on purpose, fails the merge's test: `Record::open_at` with `cursor` for
`cursor_at`, `Keys` with `next_key_after` for its `_at` form, and `At::len` with
`record_len` for `record_len_at`.

**What the borrow rule took.** Little. A read of a version and an edit are separate
statements: `let theirs = ...merge.proposal().record(key)?...; merge.put(key,
&theirs)?;`. An `At`, or a `Record` or `Keys` from one, must be let go before the next
edit, which the compiler enforces. One thing needed changing: through the trait, a
`Record` borrows the `At` it came from, and `merge.proposal()` is a temporary, so
`let mut record = merge.proposal().record(key)?;` did not compile (E0716, checked on a
small copy of the types) and had to be written as one expression or with the `At`
in a variable. `At`'s own `record`, `len` and `keys` return results that borrow the
`Merge` instead, so that line compiles, and the gate is written that way. Generic code
over `S: Snapshot` keeps the trait's signature, which ties the result to the
snapshot, and there the snapshot is always a variable already.

You answered "Yes, build step 2" on 20 November 2026. You did not comment on the
choices above, so they stand as built, and are still open to change.

### Step 2: collections on `Edit`

Built on 20 November 2026. `cargo test` (478 tests and 4 doc tests), `cargo clippy
--all-targets -- -D warnings` and `cargo fmt --check` pass, and `cargo doc` warns of
nothing in `magoi`, `model` or `collections`.

- Every edit of every class takes `&mut impl Edit` in place of `&mut Tx<C>`, and no
  signature of the library names a connector or `Tx` any more, and the class docs
  that named `Tx::append` and `Tx::compact` name `Edit`'s. The parameter keeps the
  name `tx`. The `edit` module's calls take `&mut impl Edit`, and its `len`, which an
  edit reads first, `&impl Snapshot`.
- The overwrite is `Edit::overwrite`: one edit, where it was a `RecordMut` opened,
  sought, written and finished. So `FixedList::set`, and a `SortedMap::insert` of a key
  that is there, open their record once, not twice. Two tests' expected counts change,
  and only in opens: `fixed::edits_by_index_read_one_slot_at_most` (`set`: 2 opens to
  1) and `sorted::each_call_reads_no_more_than_its_search` (a `SortedMap::insert` of a
  key that is there: 2 opens to 1). Their edits and bytes read are as before, and no
  other expectation changed.
- One class runs on a `Merge` (`collections/tests/merge.rs`): a `CollatedStringSet`
  (the reference model's catalog will be one) and a `SortedMap` are built into a base,
  a head and a proposal, and the proposal's calls are made again on the head through a
  `Merge`, as a replay will make them. The merged tree has both sides' changes, the
  overwrite of the map's value included; an insert of a name the head already has
  returns `false`, which is what a model's replay will check; and each version, read
  through its `At`, is as it was stored.
- That test builds its versions through a `Merge` whose base, head and proposal are
  one version, as a way to edit a bare tree through `Edit`. Any tree can be edited so;
  step 3's tests, which build proposals on bare trees, may use the same helper.
- The guide's `collections.md` (sections 1 and 5) says that edits take
  `&mut impl Edit`, which a `Tx` is, and gives the new costs; its snippets did not
  change, and the costs it states are the two tests above. The `collections` rules file
  and the guide's line in `CLAUDE.md` say the same. The class docs that said edits take
  the transaction now say an `Edit`.
- The batch test (`together::a_batch_of_edits_in_one_commit`), run three times on the
  development PC: 15.6 to 20.4 ms before the commit, where the collections plan
  recorded 14.6 ms, so the guide's "about 15 ms" stands. It opens 1,000 records where
  it opened 1,009, the nine overwrites of a map's value; its reads (4,402), bytes read
  (744,397) and edits (987) are as recorded.

### Step 3: record-level merges in the library

Built on 20 November 2026. `cargo test` (483 tests and 4 doc tests), clippy and fmt
pass.

**What was built.**

- `src/model.rs`: `SYSTEM_KEYS` and `is_system_key`, `Model` (`KIND` and
  `merge_function`), `register::<M>(&mut registry)` and `registry()`.
- `src/model/merge.rs`: `Change`; `Merge::unchanged`, `take`, `graft`, `check`,
  `check_one` and `apply`; `Step` (opaque, what `apply` does with one record);
  `Landed` (the changes as they landed, and whether anything was grafted); and
  `Stop`. The `DB_BREAK_APPEND_HEAD_CHECK` switch is read in `check_one`.
- `src/model/write_set.rs`: the codec, unchanged, and `write_write_set(tree, key,
  changes)`.
- `src/model/named.rs`: `KIND` (`"named"`), `WRITE_SET` (`u128::MAX`) and `Named`, the
  model and its merge function: today's `Records` rebuilt on `check` and `apply`.
- `partition/merge.rs` lost `Records`, `RECORDS`, `Change`, the codec,
  `write_write_set`, the switch and the key constants. `Registry::new()` is empty and
  `Registry::empty()` is gone.
- Callers: `test_support`, the load tool, `partition_tests/by_hand.rs` (twice) and
  `local.rs`, and `magoi/tests/local.rs` take `model::registry()`.
  `LocalConfig::default()` has an empty registry. `magoi::Tx` writes the write set in
  a `named` partition, with the codec from `model` and the key from `named`, until
  step 4; `magoi` re-exports `model::SYSTEM_KEYS` and `named::WRITE_SET` until then.
  `RECORDS` is gone; every test that made a `records` partition makes a `named` one
  (a rename only), and the tests below the models that pass the string `"records"`
  keep it.

**Where the code departs from the plan, or fills in what it leaves open.**

- **`Stop` came in this step, not step 5**, with `into_decision` and its `From`s
  (`BTreeError`, `magoi::Error`, `io::Error` and `collections::Error`), since `check`,
  `apply` and the merge function return it. So the one answer the plan says changes
  changed here: a tree error that is not a store failure in the `named` merge is now
  a `Conflict` with no detail, where `records` answered `Unavailable`.
- `check` and `check_one` return `Result<_, Stop>`: a record in conflict is
  `Stop::conflict(key)`, a violation whose detail is the key, 16 bytes little-endian,
  so a merge function passes it on with `?`. `apply` gives a `Landed`, whose `grafted`
  keeps today's rule for the merged write set: written again after any graft, a
  compaction's included, and taken from the proposal otherwise.
- **`same_prefix` names its two versions**: it is `At::same_prefix(&other, key,
  len)`, beside `At::same_record(&other, key)`, since `check` compares the base with
  the head and with the proposal. `Merge::unchanged(key)` is as section 7 has it.
  `graft(from, key, offset)` takes the version as a `btree::Snapshot`
  (`merge.head().snapshot()`), since an `At` borrows the `Merge` that `graft` edits.
- `Model` and `register` require `'static`, and `Named` is both the model and its
  merge function.
- The `magoi.rs` doc test (compiled, not run) passes `model::registry()` and
  `named::KIND`; step 4 rewrites it on the handle.

**Tests.** The `Records` cases of `partition/merge/tests.rs` moved to
`model/tests/records.rs` with only the imports, the write set's key (a local
`write_write_set` that passes `WRITE_SET`), a local `conflict` helper and the function
under test (`Named` for `Records`) changed; the registry test there now takes
`model::registry()`. `partition/merge/tests.rs` keeps `HeadOnly`'s test, and gained
one that a new registry gives `HeadOnly` to `named`. New: `model/tests/stop.rs`
(every `From` rule, `into_decision`, a detail of `MAX_DETAIL` bytes kept, and a
failed store read through a `Record`'s `io::Error` and through opening one, both
failures), and in `records.rs` a test that `check` leaves nothing pending, that a
conflict is the key's, and what `apply` says landed. No expectation changed.

- A detail over `MAX_DETAIL` is tested on `into_decision` alone: under `cargo test`
  the debug assertion fires (the test checks that it does), and in a release build
  the detail is dropped. The end-to-end case, a commit `Rejected` with no detail, is
  not run.
- With `DB_BREAK_APPEND_HEAD_CHECK=1`, `partition_tests::model::the_model_with_faults`
  fails (at `model.rs:371`), so the switch still reaches the moved check.
- The load tool's `commits` scenario, run for 2 seconds a size on the development PC
  with the empty default registry replaced by `model::registry()`: 0 commits rejected
  at 1, 4 and 4-by-4 clients, so commits from one base merge rather than come back
  `Stale`.

### Step 4: the cut

Built on 20 November 2026. `cargo test` (490 tests and 5 doc tests), clippy and fmt
pass.

**What was built.**

- `magoi::Tx`: the edit log (`edits()`, with `EditKind`: `Changed`, `Appended`,
  `Compacted`), `has_pending()` and `base_len(key)`. `Partition::pause_up_to(bound)`.
  `Error::Model(Box<dyn Error + Send + Sync>)`. `magoi` re-exports `EditKind`.
- `magoi` lost the write set, `check_key` and `Error::SystemKey`, `put_system`,
  `Partition::transact` and `Settings::max_attempts`, `retry_backoff` and
  `max_backoff`, and the re-exports of `SYSTEM_KEYS` and `WRITE_SET` (`RECORDS` went in
  step 3). `Keys` yields every key. No code of `magoi` names `model`; its docs link
  there.
- `model::changes(&tx)` (in `write_set.rs`), and `model/retry.rs`: `Backoff`
  (`max_attempts`, `first`, `max`; `another_after`, `bound`, `wait`) and
  `worth_another_attempt`.
- `named`: `begin`, `view`, `view_at`, `Tx` (every call of `magoi::Tx`, `base_len`,
  `edits` and `has_pending` apart, each edit and `record_mut` and `appender` refusing
  a system key; `keys` ending before the system keys; `commit`), `View` (`head`,
  `len`, `get`, `record`, `keys`), both a `Snapshot` and `Tx` an `Edit`, and `Error`
  (`SystemKey`, `WrongType`) with `Error::of(&magoi::Error)`, which finds it by
  downcast. `commit`: nothing pending goes straight to the inner commit (so a dropped
  handle's error still comes back); otherwise `model::changes`, the write set `put`,
  and the inner commit.

**Where the code departs from the plan, or fills in what it leaves open.**

- **The cut came before the tests moved, not after.** The handle cannot commit while
  `magoi::Tx` refuses system keys and writes a write set of its own, so the edit log
  and the handle were added, the cut made, and the tests moved, all in one go.
- `named::Error::WrongType(kind)`, for `begin`, `view` and `view_at` given a partition
  of another type: the plan's list had no error for it. `Error::of` finds the model's
  error inside a `magoi::Error`.
- `named::Tx` has no `edits`, `base_len` or `has_pending`: those are the tree
  transaction's, for a model's commit.
- `Backoff::another_after(attempt)` and `Backoff::bound(attempt)` are the plan's
  rule split out, so that a loop and a test can name them. `wait` returns the wait.
- `keys` on the handle ends the range at the key below the system keys, so a range
  that starts inside them is empty, and `..=u128::MAX` is the same as `..`.

**The hazard this step leaves, which the guide must state (step 6).** A bare
`magoi::Tx` on a `named` partition writes no metadata of its own. Built on the head,
its commit is accepted. Built off the head, its tree still holds the base entry's write
set and log, which the merge reads as this commit's: it may publish the edits that
write set names and drop the rest, or be rejected for a name it never touched, and it
returns `Ok` when it merges. (As first written here, this said the commit merged as one
that changed nothing; the review after step 6 found otherwise, and the stamp described
under "After the review" now refuses such a commit.) The client and collection tests were checked
for it: every `named` partition in them is reached through `named::begin`, or the
partition became `PLAIN`.

**Tests, and where each moved.** No expectation was weakened; these changed.

- `magoi/tests/transact.rs` moved to `model/tests/backoff.rs`, onto a commit loop in
  `test_support` (`transact_with` and `transact`), written from `Backoff::wait` and
  `worth_another_attempt` with `transact`'s rules: no run again while a commit is in
  doubt, one resume, and a stop at `max_attempts`. Every test kept its expectations:
  the retry test (three attempts, two waits bounded at 100 and 150 ms, on the
  network's clock), the closure's error (a system key refused inside it now comes back
  as `Error::Model` through `From`), and the three tests of a commit in doubt (resumed
  and added; resumed, rejected and run again; still in doubt and finished by
  `resume`). New there: `Backoff::default()` pinned at 10 attempts, 2 ms and 250 ms,
  its bounds, and `worth_another_attempt`. The test of two transactions on one base
  moved to `model/tests/named.rs`.
- `magoi/tests/appends.rs` moved to `model/tests/appends.rs`, through `named::begin`
  and the loop; its expectations stand. One line changed: "a compaction that changes
  nothing notes nothing" is now seen as a commit that sends nothing, since the handle
  has no edit log of its own.
- In `magoi`: the system-key refusals became `any_key_can_be_edited` (every edit, a
  `RecordMut`, and `keys` yielding the top keys); `put_system`'s test became one that
  a type of the application's own reads a key the client `put`; the write set test
  became `the_edit_log_holds_exactly_the_keys_edited_with_their_kinds` (with a
  `RecordMut` write and an `Appender`, both with bytes, and `base_len` and
  `has_pending`); the overwrite test checks the edit log; `a_record_cut_to_nothing...`
  now opens the last key for writing; `a_handle_that_only_reads_notes_nothing` checks
  the edit log; the failed-append test checks the edit log; the key iterator's test
  yields the top keys; the round trip of an `io::Error` carries an `Error::Model`. The
  client tests run on `PLAIN` partitions, but `local.rs`'s threads, which commit
  through the handle and the loop.
- New in `model/tests/named.rs`: the refusals of every edit, of `record_mut`, of
  `appender` and of `Edit::put`, with system keys readable; `WrongType`; `keys` against
  every range of the old iterator test, on the handle and its view; the stored write
  set, with a `RecordMut` write and an `Appender`; an edit made only through a
  `RecordMut` conflicting with another client's change, and two clients' handles on
  two records merging; a transaction that changed nothing sending nothing.
- Collections: `Model::step` takes `&mut impl Edit`, and `run` drives a `named::Tx`
  in a `named` partition and a `magoi::Tx` in a `PLAIN` one, so each random test runs
  on both. The tests in `named` partitions go through `named::begin` or the loop
  (`together.rs`'s several-collections test moved from `PLAIN` to `named` for that).
  `shapes.rs`'s composed index is written on the handle.
- The gate: `keys` on the head and the merged tree now include the system record.
- The doc test in `magoi.rs` is on the handle, and `named.rs` has one of its own.

**Checks of the tests.** Each made on purpose, then undone:

- The handle leaving every replaced key out of its write set: 12 tests fail, among
  them `named::the_write_set_holds_exactly_the_keys_edited`,
  `named::an_edit_through_a_handle_is_declared_and_merged`, the two-transaction test
  and `together::two_clients_in_a_named_partition`.
- The edit log missing a `RecordMut`'s ordinary edits: 5 fail, among them
  `edits::the_edit_log_holds_exactly_the_keys_edited_with_their_kinds` and
  `named::an_edit_through_a_handle_is_declared_and_merged`.

### Step 5: the operation log and the names

Built on 20 November 2026. `cargo test` (510 tests and 5 doc tests), clippy and fmt
pass.

**What was built.**

- `src/model/log.rs`: `Entry`, `Log` (`new`, `push`, `finish`), `EntryTooLong`,
  `MAX_LOG_ENTRY` (64 KiB), `Replayed` and `replay`, as section 9 has them. (`Stop`
  came in step 3.)
- `named`: `LOG` (`u128::MAX - 1`), `CATALOG` (`u128::MAX - 2`), `MAX_NAME` (1,023),
  `key_of` (FNV-1a at 128 bits; `key_of("a")` is the pinned
  `0xd228cb696f1a8caf78912b704e4a8964`), and on the handle `create`, `open`, `lookup`,
  `delete_name` and `names`, and `lookup` and `names` on the view; `Error` gained
  `Exists`, `Missing`, `NameTooLong` and `Catalog`. The commit finishes the log, drops
  exactly the three metadata keys from the changes, and declares the key of each name
  deleted as `Replaced`. The merge function replays the log on the head's catalog
  (`Create`, `Delete`, `Open` as section 14 has them, `Open` dropped from the stored
  log) after the check for the head and before the record-level check.

**Where the code departs from the plan, or fills in what it leaves open.**

- **`delete_name`, not `delete`**: the handle's `delete(key, offset, n)` is `Edit`'s,
  so the catalog's call needed another name. Yours to change.
- **The name rules are written once**, as three functions over `impl Edit`
  (`create_in`, `delete_in`, `open_in`) that answer whether the rule held. The client
  turns a refusal into `Error::Exists` or `Error::Missing`, inside `Error::Model`; the
  replay into a violation `[kind u8][name]`. They return `collections::Error`, so a
  catalog that does not read is `Error::Catalog` on the client and a violation with no
  detail in the merge, and a store failure under them is the error inside either way.
  The one difference between the sides is `create`'s "its key holds a record": the
  client reads its own tree; the replay reads the head, less the keys an earlier
  `Delete` of the log removed.
- **An entry bounds its name**: a name over 1,023 bytes, or not UTF-8, does not
  decode, since `Partition::begin` is public and a log can hold anything. So a
  violation's detail always fits `MAX_DETAIL`.
- The entry's encoding is `[kind u8][name]`, kind 0 `Create`, 1 `Delete`, 2 `Open`;
  the violation's detail is the failing entry's encoding.
- `NameTooLong` is returned by `create`, `open`, `lookup` and `delete_name` given a
  name over 1,023 bytes, not only by `create`; such a name cannot be in the catalog.
  `names(from)` does not check `from`, a starting point, which may be any string.
- `names(from)` returns `Names`, an iterator of `Result<String, magoi::Error>`.
- `replay` reads in pieces of 64 KiB through `replay_in_pieces`, crate-private, which
  takes the piece size, so that the tests sweep small pieces.
- `Op` and `named::catalog()` are `pub(crate)`, for the tests.

**Tests.**

- `model/tests/log.rs`: entries round trip; a log of about 230 KiB is written in runs
  and a second log replaces it; `finish` with nothing pushed removes the record; an
  entry over `MAX_LOG_ENTRY` is refused as `EntryTooLong` and one of exactly it is
  kept; every entry applied in order for pieces of 1 to 24 bytes, 4 KiB and 64 KiB
  (entries of 1 to 13 bytes, so cuts fall everywhere, inside the length too); a
  rewritten log (an entry replaced, later ones dropped) keeps the entries before as
  the proposal had them, for several piece sizes; the first entry not kept (a cut at
  0), the last dropped, and every one dropped (no record); no log in the proposal
  clears the head's; a stop ends the replay; an entry the model's `decode` refuses, a
  stored length over the limit, and a record ending inside an entry or its length are
  violations with no detail; and a replayed edit out of bounds on the head is a
  violation that `into_decision` rejects.
- `model/tests/names.rs`, on a `SimCluster`: the calls and their refusals (a key that
  holds a record, a name of 1,023 bytes, one of 1,024 refused, the empty name); every
  row of section 14's two-client table, with each detail (the `Open` assertion
  reported ahead of the record's conflict); the delete of a name whose record was
  empty in both orders against an append (the second order through `open`, since an
  append through `lookup` relies on nothing); the longest name giving a detail of
  `MAX_DETAIL`; the stored log of an entry accepted on the head (its `Open` kept) and
  of a merged one (dropped); no stale log, merged and on the head; the coverage rule;
  a malformed catalog on the head rejected with no detail, and `Error::Catalog` on the
  client; the client and the replay agreeing (30 random transactions, each committed
  on the head, then merged by hand on its own base under a head that differs only in
  one record, giving the entry's catalog); and a failed read at every one of a merge's
  reads, the replay's collection calls included, giving the store's error and never a
  rejection; and the pinned keys.
- `model/tests/names_model.rs`: 40 rounds of 2 to 4 clients creating, deleting,
  opening and appending to names and replacing records with none, from one head,
  committed in a random order, checked after each round against a model to which each
  accepted commit's calls are applied in commit order; and each entry's log, replayed
  on the catalog of the entry before (no-op entries skipped), gives its catalog. It
  asserts that more than 10 commits merged and more than 5 were rejected.
- `model/tests/stop.rs`: an `Error::Model` the model did not map is a violation with no
  detail.
- Not tested: section 16's "a violation is `Rejected` and never sent again". The tests
  see the rejection come back; none counts the commit messages sent, so the second
  half rests on the partition client keeping no resend after a final answer, which its
  own tests cover.

**Checks of the tests** (section 16), each made on purpose, then undone:

- `finish` not clearing an empty log: 5 fail (`log::finish_with_nothing_pushed...`,
  `names::no_stale_log`, the table, the agreement test, the model test).
- The replay applying a piece's entries in reverse: 6 fail (the two replay-order tests
  of `log.rs`, the stored log, the table, the failed-read test, the model test).
- A violation returned as an error: 22 fail.
- The commit not declaring a deleted name's key: 2 fail
  (`names::a_delete_of_an_empty_record_against_an_append_in_both_orders` and the model
  test).
- `check` changing the tree cannot be made: `check` takes `&self`, so the compiler
  refuses it. `records::check_changes_nothing...` checks it all the same.
- The handle leaving a key out of its write set, and the edit log missing a
  `RecordMut` edit, were run in step 4.

A note for whoever runs such checks: restoring a file from a copy can give it an
older time than the last build, and then `cargo test` runs the broken build; touch the
file.

### Step 6: tidy-up

Done on 20 November 2026.

- **The client guide**, all four files rewritten (by a subagent, then checked here):
  `introduction.md` on the reference model's handle, with `model::registry()` in every
  setup and the bare tree transaction's hazard stated; `transactions.md` with a commit
  loop written from `Backoff` and `worth_another_attempt` in place of `transact`;
  `merge-functions.md` with `named` (its rules, names, replay and a two-client table of
  24 rows) and a section on writing a data model, whose worked model (counters, with
  a log, a replay and a violation) compiles from outside the crate; `collections.md` on
  `Edit`, with the new costs. Every snippet was compiled and run on a `Magoi::local`
  system, but the two `InDoubt` pieces, compiled only, as the guide says. The examples
  were kept in the session's scratchpad and run again here after the guide came back:
  the table, the loop under a forced conflict, a name race and three attempts in
  conflict, the worked model with commits off the head, and the collections; and,
  after the last edit of the guide, a check that each of its 18 snippets is in one of
  those examples. The prose no example exercises was read against the code (the call
  and error tables, the two-client table against the rerun, the quoted values), and
  `transactions.md` section 4 now says what the write set holds. No `records`, `transact`, `put_system` or
  `Error::SystemKey` is left in the guide.
- What the runs found, now in the guide and in `CLAUDE.md`: the three behaviours
  `CLAUDE.md` listed still hold on `named`; an append through `lookup` (no assertion),
  after another client deleted the name of an empty record, merges and leaves a record
  with no name, whose name `create` then refuses until the record is removed by key,
  as the plan warned; a bare `magoi::Tx` on a `named` partition misbehaves off the
  head (see "After the review"); and a 16-byte
  conflict detail can be read both as a record's key and as a name entry of 15 bytes,
  which the guide says how to tell apart.
- **Two changes to the code** that the guide's runs called for:
  `model::register::<M>(&mut registry)` did not compile without the block store as a
  second type argument, so `register` now takes the registry as
  `&mut Registry<impl BlockStore + 'static>`, and `register::<M>` works as the plan
  wrote it; and `At::keys`'s doc no longer says it leaves out system keys.
- `CLAUDE.md`: "Three kinds of work", writing a data model among them; the
  architecture index names `.claude/rules/model.md`; a third rule that holds
  everywhere (a module names only modules below it); the client guide's description,
  its table of what to update (with rows for `named` and for the model library) and
  the defaults it quotes (`Backoff`'s, the 1,023-byte name, the 64 KiB log entry); the
  behaviours the runs showed, five now; and this plan moved to the built plans.
- `.claude/rules/model.md` is new. The `magoi`, `partition`, `collections` and
  `load-tool` rules say what changed.
- `docs/handoff.md`: the plan is under "Built, not committed yet"; the collections
  plan, committed as `d07caff`, is no longer listed as uncommitted.
- The batch test, run three times by the subagent on the handle: 16.1, 15.2 and 14.0 ms
  before the commit; the guide's "about 15 ms" stands.
- The load tool's `all` ran on the development PC, exit 0; its `commits` scenario
  rejected none at 1, 4 and 4-by-4 clients.

### After the review

A second reader, a Fable agent, reviewed the work since `93b3731` on 20 November 2026,
read-only, running its experiments in a copy. It found the layering clean and confirmed
the counts (510 tests and 5 doc tests). Its findings, and what was done:

1. **A bare `magoi::Tx` on a `named` partition carries the base entry's metadata.**
   Its tree opens at the base, so the base entry's write set and log are still in it,
   and the merge takes them as the proposal's. Off the head, a commit can publish the
   edits that write set names and drop the rest, returning `Ok`, or be rejected for a
   name it never touched. Confirmed by the reviewer on a `SimCluster`. A cheap test of
   "no metadata written" does not work (a commit that only creates a name writes an
   empty write set, which looks like none). **Fixed, at your word, with a stamp:** a
   fourth metadata key, `named::STAMP` (`u128::MAX - 3`), which the handle's commit
   sets to its base's index (8 bytes little-endian), and which the merge checks first:
   a proposal whose stamp is not the job's base index is a violation with no detail,
   on the head and off it. A bare transaction's tree holds an older commit's stamp, or
   none, so its commit is refused. A merged entry takes the proposal's stamp. The
   partition service's tests and the load tool, which build proposals by hand, write
   the metadata with the new `named::write_metadata(tree, base, changes)` (the write
   set, the stamp, and no log); the two tests that commit a bare transaction on purpose
   write the stamp themselves. Tested by `names::a_bare_transaction_is_refused` (the
   reviewer's case off the head, refused with the records unchanged, and on the head),
   which fails when the check is taken out. The guide, `CLAUDE.md` and the rules say
   so; they had first said such a commit merged as one that changed nothing.
2. **`create`'s "its key holds a record" differed between the client and the replay.**
   The client checked its own tree; the replay, the head less the keys an earlier
   `Delete` of the log removed. So a transaction that removed a record with no name
   and then created its name committed on the head but was rejected off it.
   **Fixed:** the replay also leaves out a key the proposal's write set declares when
   the head left that record as it was in the base, so the record-level merge decides
   it (the proposal's record, or a conflict if the head changed it). A record another
   client wrote at the key meanwhile is still the `Create`'s violation. This changes
   section 14's step 3 rule. Tested by
   `names::a_record_with_no_name_removed_before_its_name_is_created`.
3. **A raw write of a name's key after another client created the name merges**, and
   the name then points at bytes written without it; in the other order the `create`
   is refused. **Recorded as a known limit**, in the guide ("What `named` does not
   do") and the rules; pinned by `names::a_record_written_at_a_names_key_by_another_client`,
   which also tests the replay's own check in the other order.
4. **A name call that fails part way could leave the catalog edited with no log
   entry** (from reading). **Fixed:** `create`, `open` and `delete_name` run their
   editing steps through `steps`, which marks the handle if one fails other than with
   the model's own refusal; `commit` then refuses with the new
   `named::Error::Interrupted` and sends nothing. A read that fails before a call edits
   anything (`create`'s check of the key) leaves the transaction as it was. Tested by
   `names::a_name_call_that_fails_refuses_the_commit`.

**Test gaps closed**, each checked by its mutant failing exactly that test:
`log::a_whole_entry_over_the_limit_does_not_decode` (the replay's length limit, with
the entry's bytes all there); `log::a_rewritten_log_longer_than_a_run` (a rewrite
appended in runs, each once); `named::keys_end_before_the_system_keys` now has a record
at the first system key, written by a bare transaction on the head;
`records::a_compaction_declared_shorter_than_the_base_conflicts` (`check_one`'s
`base.len == upto`); `edits::every_handle_edit_is_in_the_edit_log` (a `RecordMut`'s
`insert`, `delete`, `insert_zeros`, `truncate` both ways, `append`, and a run applied
on drop). The replay's own "its key holds a record" is the second test of finding 3.
The section 16 items without a cluster test (a replayed edit out of bounds, a failed
read in a replay, a detail over `MAX_DETAIL`) stay tested on `into_decision` and a
merge function run by hand.

**Documentation corrected:** the hazard (above); "whose name can never be created
again" (a transaction can remove the record by key and then create the name);
`NameTooLong` and `names(from)`; two stale lines of `.claude/rules/magoi.md` and one of
`.claude/rules/model.md`.
