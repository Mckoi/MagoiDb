# Client guide: merge functions and data models

A partition's *merge function* decides, for every commit, whether the client's new
version is accepted, merged with what others committed meanwhile, or rejected. It is
what makes a partition strict or loose. A *data model* owns a partition type: the
type's merge function, and the handle its clients use. This file describes the
default, `HeadOnly`, the reference model `named`, and how to write a data model with
the library `db::model`. Read [`introduction.md`](introduction.md) and
[`transactions.md`](transactions.md) first.

## 1. What a merge function is

- **The partition's type selects it.** The type is a string given to
  `create_partition`, and cannot be changed. The partition servers hold a registry from
  type to function. A type with no function there gets the default, `HeadOnly`.
- **It runs on every commit**, on the partition's primary, one commit at a time.
- **It works from three versions:**
  - the **base**: the version the client's transaction started from;
  - the **head**: the last committed version, which may be later than the base;
  - the **proposal**: the version the client built.
- **It compares the three trees directly**, so its cost does not grow with how many
  commits went by. It may also read the entries between the base and the head, whose
  roots the job carries, up to the partition server's `max_between` (4,096 by
  default); most functions never do. `tables` reads their logs to bring an index built
  beside other writers in line with the rows they wrote.
- **It answers one of three things:**

| Answer | Effect | When |
| --- | --- | --- |
| Accept | The proposal's root becomes the head as it is. | Only when the base is still the head. |
| Merge | A tree the function built on the head becomes the head. | When others committed since the base, and the client's changes can be put on top of theirs. |
| Reject | Nothing is added. The client gets `Error::Rejected` with the reason. | When they cannot. |

Why the base is needed: where a record differs between the head and the proposal, only
the base tells whether the client changed it, someone else did, or both.

**The metadata.** A function does not search the trees for what the client changed.
The model's handle declares it, in records of the proposal that the model keeps at
system keys, and the function reads them. `named` keeps three: a *write set* at
`named::WRITE_SET` (`u128::MAX`), the records the commit changed and how, an
*operation log* at `named::LOG` (`u128::MAX - 1`), what it did to the names, and a
*stamp* at `named::STAMP` (`u128::MAX - 3`), the index of the entry the commit was
built on. The format belongs to the model. The handle writes it; applications never do.
A proposal's tree starts as its base, so metadata a commit does not write is its
base's: the stamp is how `named` tells its handle's commits from one made without it.

## 2. The default: `HeadOnly`

Accept if the base is the head. Otherwise reject `Stale`.

- Every committed transaction saw every commit before it. The partition's history is
  exactly as if the transactions ran one after another.
- Any two transactions open at the same time that both write cannot both be added on
  their first attempt, whatever they touch. The loser runs again on the new head.
- It reads no metadata.
- Any type string that is not registered gets it. With `db::model::registry()` that
  means every type other than `"named"` and `"tables"`; with the empty registry of
  `LocalConfig::default()`, every type, `"named"` included.

Use it where rules span the whole partition and commits are not frequent, or as the
safe choice while a data model is still being worked out.

## 3. `named`

Type string `"named"`, the constant `named::KIND`, in `db::model::registry()`. It has
two parts: records by key, each merged as a unit, so that transactions that change
different records never conflict; and a catalog of names over them, whose rules the
merge checks again on the head.

### Records

A proposal built on the head is accepted. Otherwise, after the names (below), the
function looks, for each record the write set names, at whether the head changed that
record since the base:

| The commit's change to the record | The head did not change it | The head changed it |
| --- | --- | --- |
| **Replaced** (any ordinary edit) | The proposal's record is taken. | `Conflict` |
| **Appended** (only explicit appends) | The proposal's record is taken. | Merged, if the head left the record's bytes from the base stored as they were: the commit's appended bytes are put after the head's. Otherwise `Conflict`. |
| **Compacted** (only `compact`) | The proposal's record is taken. | Merged, if the head left the record's bytes from the base stored as they were: the compacted record is taken and what the head added follows it. Otherwise `Conflict`. |

- "Stored as they were" is about how the bytes are stored, not what they are. Explicit
  appends by others always leave the earlier bytes as they were. A replacement, an edit
  inside the record, a removal and a compaction do not, even when the bytes come out
  the same.
- Every record is checked before anything is changed. One conflict rejects the whole
  commit; a commit is never half applied.
- Records the commit did not change come from the head. So the merged version holds the
  others' changes and this commit's.
- "Changed" means stored again, not different bytes. A `put` of the same bytes the
  record already had counts as a change.
- A record's `Conflict` carries the key of the first record that could not be merged,
  as 16 bytes little-endian. A conflict with an empty detail means the metadata could
  not be read, which a transaction made through the handle never causes.

```rust
let mut tx = named::begin(&db1)?;
tx.put(RecordKey::from_u128(1), b"mine")?;

let mut theirs = named::begin(&db1)?;           // another client, which commits first
theirs.put(RecordKey::from_u128(1), b"theirs")?;
theirs.commit()?;

match tx.commit() {
    Err(Error::Rejected { reason: CommitRejection::Conflict(detail), head }) => {
        // This transaction logged no name, so the detail is a record's key.
        let bytes: [u8; 16] = detail[..].try_into().expect("a key");
        let key = RecordKey::from_u128(u128::from_le_bytes(bytes));
        println!("record {key} changed between the base and entry {}", head.index);
    }
    other => println!("{other:?}"),
}
```

### Names

The catalog is one record, at `named::CATALOG` (`u128::MAX - 2`): the names, in byte
order (a `CollatedStringSet`, [`collections.md`](collections.md)). A name's record is
at the name's hash, `named::key_of(name)`, so the catalog holds the names alone.

| Call | On the client | In the log | In the merge, on the head |
| --- | --- | --- | --- |
| `create(name)` | Refused (`Exists`) if the name is there, or its key holds a record | `Create` | `Conflict` if the name is there, or its key holds a record in the head that the record-level merge does not decide (below) |
| `open(name)` | Refused (`Missing`) if the name is not there | `Open`, an assertion | `Conflict` if the name is not there. Not kept in the stored log |
| `lookup(name)` | `None` if the name is not there | Nothing | Nothing |
| `delete_name(name)` | Refused (`Missing`) if the name is not there. Removes the record too | `Delete`, and the record's key in the write set as Replaced | `Conflict` if the name is not there. The record is merged as any other |
| `names(from)` | The names in byte order, from `from` on | Nothing | Nothing |

- The merge replays the log before it looks at the records, so a refused name is
  reported ahead of a record's conflict. Its detail is the log entry: `[kind u8][name]`,
  kind 0 for `create`, 1 for `delete_name`, 2 for `open`. A name is at most 1,023
  bytes, so the detail fits the 1,024 bytes a detail may have. A name of 15 bytes gives
  a detail of 16 bytes, as a record's key does: only a transaction that logged no name
  can take a 16-byte detail for a key.
- On the head nothing is replayed: the client's own checks ran against the same tree.
- In the merge, the head's record at a created name's key does not count if the
  record-level merge decides it: if the transaction deleted the name earlier, or if it
  declares the key (it removed a record with no name, then created the name) and the
  head left that record as it was in the base. Then the record is the transaction's,
  and a change the head made to it meanwhile is the record's conflict.
- A name call that fails part way, on a block that could not be read or written, may
  leave the catalog edited without its log entry. The handle then refuses to commit
  (`named::Error::Interrupted`). A refusal (`Exists`, `Missing`) edits nothing.
- `delete_name` declares the record's key even when the record was empty, so that
  another client's append to it is a conflict, not a record left with no name.
- `open` is how a transaction relies on a name. Through `lookup` it relies on nothing:
  an append to the record of a name that another client deleted while the record was
  empty is merged, and leaves a record with no name.
- Each entry of the commit log carries the operation log of the commit that made it:
  whole for a commit accepted on the head, and without its `Open` entries for a merged
  one. A commit that logged nothing leaves no log record.

### What that means for two clients

Both begin from the same head. A commits first, then B. Every row was run on a `named`
partition.

| A does | B does | B's commit |
| --- | --- | --- |
| `put(1, ..)` | `put(2, ..)` | Merged. The new head has both. |
| `put(1, ..)` | `put(1, ..)` | `Conflict` on record 1. |
| `put(1, ..)` | only reads record 1, `put(2, ..)` | Merged. Reads are not checked. |
| `append(3, a)` | `append(3, b)` | Merged. Record 3 ends with `a` then `b`. |
| `put(3, ..)` on an existing record | `append(3, b)` | `Conflict` on record 3. |
| `put(3, x)`, creating record 3 | `append(3, b)` | Merged. Record 3 is `x` then `b`: B appended to a record with nothing in it, and still does. |
| `insert(3, ..)` at the record's end | `append(3, b)` | `Conflict` on record 3, as a rule. A's bytes were not an explicit append. |
| `append(3, a)` | `put(3, ..)` | `Conflict` on record 3. |
| `append(3, a)` | `compact(3)` | Merged. The compacted bytes, then `a`. |
| `compact(3)` | `append(3, b)` | `Conflict` on record 3. Run again on the new head, the append goes through. |
| `remove(1)` | `put(1, ..)` | `Conflict` on record 1. |
| `create("x")` | `create("y")` | Merged. Both names are there. |
| `create("x")` | `create("x")` | `Conflict`, `[0]x`: `x` exists. |
| `delete_name("x")` | `delete_name("x")` | `Conflict`, `[1]x`: `x` is missing. |
| `delete_name("x")` | `open("x")`, then appends to its record | `Conflict`, `[2]x`: `x` is missing, by the `Open` assertion, reported ahead of the record's conflict. |
| `delete_name("x")`, its record empty | `lookup("x")`, then appends to its record | Merged. The record is there with no name, and `create("x")` is refused, since its key holds a record, until a transaction removes the record by key and then creates the name. |
| `delete_name("x")`, its record not empty | `lookup("x")`, then appends to its record | `Conflict` on `x`'s record. |
| changes `x`'s record | `delete_name("x")` | `Conflict` on `x`'s record. |
| appends to `x`'s record, which was empty | `delete_name("x")` | `Conflict` on `x`'s record. The delete removed nothing, and declared the key all the same. |
| appends to `x`'s record | `delete_name("x")`, `create("x")` | `Conflict` on `x`'s record. |
| appends to `x`'s record | appends to `x`'s record | Merged. Both appends, in commit order. |
| changes a record with no name | `create("x")` | Merged. |
| changes a record with no name | `delete_name("x")`, `create("x")` | Merged. |

So a compaction never loses to appends that were committed while it ran, but an append
that was open while a compaction was committed runs again. Compact rarely, and from
one place.

### Explicit appends

An append merges only if the transaction made it as an *explicit append*: `append`,
`RecordMut::append`, or writes to an `Appender` (`appender`). Bytes added at the end
any other way (`insert` at the record's length, `Write` on a `RecordMut` positioned at
the end) are an ordinary change, and conflict.

A record that one transaction both appends to and changes in another way is Replaced.

Appends land in commit order. So where a transaction's bytes end up is known only once
it is committed. The write set of the committed entry says where:

```rust
use db::model::{Change, decode_write_set};

let mut tx = named::begin(&db1)?;
tx.append(key, b"[entry]")?;
let head = tx.commit()?;

let view = named::view_at(&db1, head.index)?;
let changes = decode_write_set(&view.get(named::WRITE_SET)?).expect("a write set");
for (changed, change) in changes {
    if let (true, Change::Appended { from }) = (changed == key, change) {
        // This commit's bytes are at `from .. from + 7` in the record at `head`.
        assert_eq!(&view.get(key)?[from as usize..][..7], b"[entry]");
    }
}
```

All the bytes one transaction appended to a record stay together, in the order it
appended them.

### The write set of `named`

A sorted list of 25-byte entries, one for each record the commit changed:
`[key u128][kind u8][value u64]`, little-endian.

| Kind | `Change` | Value |
| --- | --- | --- |
| 0 | `Replaced` | 0 |
| 1 | `Appended { from }` | Where the appended bytes start: the record's length in the entry before. |
| 2 | `Compacted { upto }` | The record's length when it was compacted. |

- The handle builds and writes it at commit, from the edit log, leaving out its own
  three system keys and adding the record of each name deleted. Every edit through the
  handle refuses a system key, so an application cannot write it by mistake.
- Every entry of the log carries the write set of the commit that made it, describing
  the difference from the entry before. After a merge that grafted a record, the
  function writes it again, so that an append's `from` is where the bytes really
  landed.
- Any client can read it from a view or a transaction with `get(named::WRITE_SET)` and
  `db::model::decode_write_set`. It is a cheap way to see what a commit changed. An
  entry added when a primary takes over repeats the tree before it, write set included.

### What `named` does not do

- **It does not check reads**, apart from names opened. A transaction that reads record
  1 and writes record 2 is merged even if another commit changed record 1 meanwhile. If
  a decision rests on a record, change that record in the same transaction (rewrite it,
  even with the same bytes), so that a change by someone else is a conflict. This
  cannot guard a record that is missing: removing a missing record changes nothing and
  declares nothing, so a decision that rests on a key being absent is not protected if
  another commit creates it. Create the record in the same transaction, give it a name
  (a `create` of a name that another commit created is refused), or use a stricter
  type.
- **It enforces no rule between records** but the names': no uniqueness beyond the key
  and the name, no totals, no references.
- **It does not merge inside a record**, apart from appends and compactions. Two
  clients editing different parts of one record conflict. Data that different clients
  change independently belongs in different records.
- **It takes no commit made without its handle.** A bare `magoi::Tx` writes no
  metadata, so its tree carries the base entry's; its stamp is not its base's index,
  and the merge refuses it, on the head and off it
  ([`introduction.md`](introduction.md), section 4). A commit that writes the stamp
  itself is trusted as the handle's are.
- **It does not tie a name's key to the name.** The key is a record like any other: a
  client that writes `key_of("x")` without the name, after another client created `x`,
  is merged, and `x` then names those bytes. In the other order the `create` is
  refused, since the key holds a record. Write a named record through its name.

## 4. Writing a data model

When neither fits, write a data model: a type string, a merge function registered
under it, and a handle its clients use. The library `db::model` has the parts every
model shares. A model built with it uses public items only, and compiles outside this
crate, as the worked model below does.

What was run for this section, from outside the crate on a local system: the worked
model, and a model of records by key whose handle declares its changes with `changes`
and `encode_write_set` and whose merge function uses `check`, `apply`, `Landed` and
`take` (two appends merged, with the merged write set's `from` where the bytes landed;
two `put`s of one record a `Conflict` with its key), and `push` refusing an entry over
`MAX_LOG_ENTRY`; and, on 4 December 2026, the model of notes whose search is stopped.
`unchanged`, `graft`, `check_one` and `tree` were compiled only.
`Replayed::Replace` and `Drop`, a detail over 1,024 bytes, and a replay past
`evaluate_timeout` were not run for this guide: they are as the rustdoc and the
crate's own tests have them.

| The library gives | The model gives |
| --- | --- |
| One read and write interface on both sides of a commit: `Snapshot` and `Edit`, `Merge` and `At` | Its handle, its API and its commit |
| Record-level merges, the append graft and the write set's encoding | Which keys use them, and the key layout |
| The log container and the replay loop | The entry type and its encoding, what each entry does or checks, and what is a violation |
| `Stop`, which turns model code's errors into an answer | The detail of a violation |
| The backoff parts ([`transactions.md`](transactions.md), section 7) | Whether to run a commit again |
| `Model`, `register` and `registry` | The type string |

### One interface on both sides

Model code that runs on the client and again in the merge is written against
`Snapshot` and `Edit` ([`introduction.md`](introduction.md), section 4). On the client
they are the tree transaction, `magoi::Tx`, from `Partition::begin`, which takes any
key and knows nothing of the model; in the merge, `Merge`. So a rule is written once:
the client checks it against its base, and the merge against the head.

A merge function wraps what it is given, `Merge::new(job, tree)`:

- `merge.base()`, `merge.head()` and `merge.proposal()` each give an `At`, a `Snapshot`
  of that stored version, with `same_record(&other, key)` and
  `same_prefix(&other, key, len)` (whether two versions store a record, or its first
  `len` bytes, as the same leaves; neither reads record data) and `snapshot()`.
- As a `Snapshot`, `Merge` reads the merged tree so far: the head, with the edits made
  through it. That is what a rule must be checked against. As an `Edit`, it takes any
  key.
- `merge.job()` gives the job, a `Proposal`: `base` and `head` (each an index and a
  version), `proposal`, and `between`, the version of each entry after the base and
  before the head, oldest first, leaving out an entry whose root is the one before it
  (a no-op entry is one), or `None` when there were more than the partition server
  sends. `job().base_is_head()` tells whether anything was committed since the base.
- `merge.between()` gives an `At` for each entry between and then the head, oldest
  first, or `None` when the job carried no roots. `model::read_log(&at, key, f)` reads
  a log at one of them, calling `f` with each entry, in pieces of 64 KiB as `replay`
  reads the proposal's; a log that does not decode is a violation with no detail. A
  merge that reads many has its cost grow with them: it must count, and stop with an
  answer, well before `evaluate_timeout`, since it has no clock.
- `merge.unchanged(key)`: whether the head left the record as the base had it.
  `merge.take(key)`: makes the merged record the proposal's, by graft, removing it if
  the proposal has none. `merge.graft(from, key, offset)`: puts version `from`'s
  record, from `offset` on, after the merged record's end. None of them reads record
  data.
- `merge.tree()`: the `BTree` itself, for a call the library does not wrap.

**The borrow rule.** An `At` borrows the `Merge`, so a merge reads a version, lets go
of what it read from, and then edits. Reads return owned bytes, so nothing is lost by
this. `At`'s own `record`, `len` and `keys` borrow the `Merge` rather than the `At`, so
`let mut record = merge.head().record(key)?;` compiles, and the record can be kept in a
variable until the next edit.

### Record-level merges

The rules of section 3's table, as library calls that know no key:

- On the client, `model::changes(&tx)` turns the tree transaction's edit log
  (`Tx::edits()`) into record changes: `(RecordKey, Change)`, `Replaced` for a record
  changed in any way, `Appended { from }` and `Compacted { upto }` with the record's
  length in the base. `encode_write_set` and `decode_write_set` are section 3's format.
  Where the model stores its write set is its own choice.
- In the merge, `merge.check(&changes)` gives a `Step` for each change, or the first
  record in conflict. It reads the base, the head and the proposal, never the merged
  tree, and changes nothing. `merge.check_one(key, change)` is the same for one record,
  for a model that holds different keys to different rules.
- `merge.apply(&changes, &steps)` makes the clones and grafts, and returns a `Landed`:
  `changes`, with each grafted append's `from` set to where its bytes landed, and
  `grafted`, whether any record was grafted. If none was, the proposal's write set is
  right for the merged entry as it is (`merge.take`); otherwise write `landed.changes`
  again, so that each entry's write set describes its difference from the entry
  before.
- The append graft is section 3's: only explicit appends count, a record edited in any
  other way in the same transaction is `Replaced`, where the bytes land is known only
  from the new head, and an append open while a compaction of its record commits is a
  conflict.

### The operation log

A model that needs more than record-level merges logs what a transaction did, and the
merge replays it on the head.

- **The entry type** is the model's: it implements `Entry`, with `encode` and
  `decode` (`None` for bytes that do not decode). An entry is an *action*, which
  changes something when replayed, or an *assertion*, which only checks. The log record
  is entries one after another, each `[length u32][bytes]`, little-endian, and the
  library never looks inside one. An entry is at most 64 KiB (`MAX_LOG_ENTRY`).
- **On the client**, a `Log<E>` belongs to one transaction: `Log::new(key)`, then
  `push(&mut edit, &entry)` for each entry, and `finish(&mut edit)` at commit, in every
  commit that has anything pending. `push` refuses an entry over `MAX_LOG_ENTRY` with
  `EntryTooLong`, inside `Error::Model`. A long log is written to its record in runs of
  64 KiB as it grows, not held beside the tree. `finish` with nothing pushed removes the
  record, so that an entry never carries the log of the commit before.
- **In the merge**, `replay(&mut merge, key, apply)` reads the proposal's log and calls
  `apply(&mut merge, entry)` for each entry, in order. `apply` makes the entry's change
  on the merged tree, or checks its assertion, with the base, the head and the proposal
  in reach, and returns what to store: `Replayed::Keep` (the entry as it was),
  `Replace(entry)` (another, such as an id assigned in the merge) or `Drop` (an
  assertion need not be kept). A `Stop` from `apply` ends the replay. `replay` reads the
  log in pieces of up to 64 KiB and lets each read go before it applies their entries,
  so `apply` is free to edit.
- **The merged log** is stored by `replay` itself: taken from the proposal by graft if
  every entry was kept, and written again from the first that was not. A proposal with
  no log leaves the merged tree with none, whatever the head had. A log that does not
  decode is a violation with no detail.

**The coverage rule.** Off the head, every key a transaction edited must be one of:

1. the model's own metadata (its log, its write set), which the merge writes itself;
2. a record that the replay makes again on the head;
3. a record declared as a record change, and merged by `check` and `apply`.

A key that is none of these is dropped from the merged tree without an error.
`Tx::edits()` lists every key edited, so a model's commit takes that list, leaves out
the keys of the first two kinds and declares the rest, as `named`'s does. The library
cannot check this. A model's tests must.

**Three rules a model with a log keeps**, which the library cannot check:

- **An action that relies on a record being empty or missing declares the record's key
  itself.** Removing a missing record is no edit, so the edit log does not list it, and
  left undeclared the action merges past another client's change to that record.
  `named`'s `delete_name` is the case.
- **Keys handed out before the commit must not collide.** Two clients that take the
  next id from a counter record conflict on that record. Keys from a hash of a name, as
  `named`'s are, or random 128-bit keys, need no renumbering in the merge.
- **An action must replay correctly on a tree the client did not see.** "Add 5"
  replays; "set to 105", computed from a read of 100, undoes another client's change.
  Where an action cannot be made relative, log an assertion beside it.

**Cost.** The replay runs on the partition's one merge worker, which evaluates one
commit at a time, and every commit to the partition waits for it. A log too long to
replay within `evaluate_timeout` (30 seconds by default) can be committed only on the
head, where nothing is replayed. The library sets no limit on a log's length.

### Failures and rejections: `Stop`

Model code returns `magoi::Error`; `evaluate` returns `BTreeError`. `Stop` joins them,
by one rule: only a block store failure is a failure.

- `Stop::Failed(err)`: the block store failed, and another try may not. Only a
  `magoi::Error::Tree` holding `BTreeError::Store` becomes one.
- `Stop::Violation(detail)`: the commit can never be added. A model makes one from its
  own refusal, with a detail of its own. `?` makes everything else a violation with no
  detail: every other tree error (out of bounds, too large, corrupt), an
  `Error::Model` the model did not map itself, any other `magoi::Error`, and a
  `collections::Error` other than `Magoi` (a record that is malformed on the head is
  malformed every time; `Magoi` is judged by the error inside it).
- `Stop::conflict(key)`: a record's conflict, the key as the detail, as `check` gives.
- `Stop::into_decision(result)` turns a `Result<Decision, Stop>` into what `evaluate`
  returns: a decision as it is, a violation as `Reject(Conflict(detail))`, a failure as
  the error. A detail over 1,024 bytes (`db::wire::partition::MAX_DETAIL`) would not
  reach the client, so it becomes a violation with no detail, and a debug assertion
  fails.

Why a violation must be a rejection: a failure, an `Err`, a panic or a job that runs
past `evaluate_timeout` is answered `Unavailable`, which the client sends again until
`commit_timeout`, and then reports `InDoubt`; a `resume` sends it again too. A rule
that fails the same way every time would make every such commit hang for a minute and
end in doubt, although it can never be added. Anything that would give the same answer
every time is a violation.

### The contract

1. **Accept only when `job.base_is_head()`.** Accepting an older base would drop
   everything committed since. The worker refuses it and treats it as a failure.
2. **To merge, leave the tree holding the result and return `Merge`.** The worker
   stores it. The tree starts at the head, so everything the function does not touch
   stays as others committed it.
3. **Put the commit's metadata on the merged tree**, so that each entry's describes
   the commit that made it: `replay` stores the log; a write set is taken from the
   proposal or written again from `Landed`.
4. **A reject or an error after edits is harmless.** The worker throws the tree's
   changes away after every job.
5. **On the head, the client's checks ran against the same tree**, so a model may
   accept at once, as `named` does. A model that trusts its clients less may check
   there too: the function is called on every commit.
6. **Reject what can never pass; fail only on the block store** (`Stop`, above).
7. **A detail is at most 1,024 bytes**, and means whatever the model says.
8. **The function believes the metadata.** A change the client makes and does not
   declare is published by an accept and dropped without notice by a merge. The handle
   must declare everything (the coverage rule), and must be the only way clients reach
   the tree transaction.
9. **Refuse system keys named as data** in a write set, as `named` does.
10. **Keep it cheap.** Every commit to the partition waits for it. Compare with
    `same_record`, and avoid reading records whole.

The function may keep state between commits (`&mut self`), such as a parsed schema.
Each partition gets its own instance, made by the factory in the registry. It must be
`Send`, and generic over the store (`S: BlockStore`).

### Stopping a call

A model whose calls can run long can let another thread stop one, with the flag of the tree
transaction its handle holds ([`introduction.md`](introduction.md), section 4). The tree looks
at it at every block read and every edit, and the call fails as it would for a block that
cannot be read:

```rust
use db::magoi::{BTreeError, Error, RecordKey, StopFlag, StopReason, Tx};

/// A transaction of a model of notes, each a record.
struct Notes {
    tx: Tx,
}

impl Notes {
    /// The first note that holds `text`, which is not empty, unless another thread sets
    /// `stop` first.
    fn search(&mut self, text: &[u8], stop: &StopFlag) -> Result<Option<RecordKey>, Error> {
        self.tx.set_stop(Some(stop.clone()));
        let found = self.find(text); // Every read in it looks at the flag.
        self.tx.set_stop(None);
        found
    }

    fn find(&self, text: &[u8]) -> Result<Option<RecordKey>, Error> {
        for key in self.tx.keys(..) {
            let key = key?;
            if self.tx.get(key)?.windows(text.len()).any(|w| w == text) {
                return Ok(Some(key));
            }
        }
        Ok(None)
    }
}

let mut notes = Notes { tx: partition.begin()? };
notes.tx.put(RecordKey::from_u128(1), b"buy milk")?;
let stop = StopFlag::new();
assert_eq!(notes.search(b"milk", &stop)?, Some(RecordKey::from_u128(1)));
stop.stop(StopReason::Cancelled); // From any thread, at any time.
let stopped = notes.search(b"milk", &stop);
assert!(matches!(stopped, Err(Error::Tree(BTreeError::Stopped))));
```

The rest is the model's, which `tables` is the worked example of:

- **Call `check_stop` before the first edit of a write**, so that a stop up to then changes
  nothing: no edit was tried, and the transaction can still commit.
- **End the transaction when a write of several edits stops part way.** `magoi::Tx` refuses to
  commit after an edit that failed, but not after a read that failed between two edits.
- **Call `check_stop` in long work that reads nothing**, such as a sort.
- **Count your own memory**, and stop the flag with `StopReason::Memory` past what you allow.

A commit is not stopped: `commit` takes the flag out first.

### A model, and the registry

The trait `Model` names a type string (`KIND`) and its merge function
(`merge_function::<S>()`). `model::register::<M>(&mut registry)` registers it, for
whatever block store the registry is over. `model::registry()` is a registry with every
model of the library: `named`, and `tables` ([`tables.md`](tables.md)), whose
function is `tables::Tables`.

The registry is part of the system's configuration, set before the system starts.
Every start of the system must register the same functions. A partition whose type is
not registered in this run is handled by `HeadOnly`, silently.

### A worked model: counters

A counter is a `u64` that clients add to and take from, and that never goes below 0.
Two clients adding to one counter should both go through, which `named` cannot do:
both rewrite the record, and the second conflicts. So this model logs each change as
an action relative to what the counter holds, and its merge function replays the log
on the head. Its handle wraps `Partition::begin`, its commit writes the log through the
tree transaction's `Edit`, and its merge function rejects a take that would go below 0
on the head.

```rust
use std::fmt;
use std::io::Read;

use db::btree::{BTree, BTreeError};
use db::magoi::{BlockStore, Edit, Error, Head, Partition, RecordKey, Snapshot, Tx};
use db::model::{Entry, Log, Merge, Model, Replayed, Stop, replay};
use db::partition::{Decision, MergeFunction, Proposal};

/// The type string.
const KIND: &str = "counters";

/// Where a commit writes its log: a system key, so that it is never taken for data.
const LOG: RecordKey = RecordKey::from_u128(u128::MAX);

/// The model's own refusals, each inside an `Error::Model`.
#[derive(Debug)]
enum Refused {
    /// `begin` was given a partition of another type.
    WrongType(String),
    /// The record holds something other than a counter.
    NotACounter(u64),
}

impl fmt::Display for Refused {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Refused::WrongType(kind) => write!(f, "a partition of type {kind:?}"),
            Refused::NotACounter(id) => write!(f, "record {id} is not a counter"),
        }
    }
}

impl std::error::Error for Refused {}

/// An entry of the log. Both are actions relative to what the counter holds, so that
/// they replay on a head the client did not see.
#[derive(Debug, Clone, Copy)]
enum Op {
    /// Adds `n` to counter `id`.
    Add(u64, u64),
    /// Takes `n` from counter `id`. Its rule: a counter never goes below 0.
    Take(u64, u64),
}

/// `[kind u8][id u64][n u64]`, little-endian.
impl Entry for Op {
    fn encode(&self, out: &mut Vec<u8>) {
        let (kind, id, n) = match *self {
            Op::Add(id, n) => (0, id, n),
            Op::Take(id, n) => (1, id, n),
        };
        out.push(kind);
        out.extend_from_slice(&id.to_le_bytes());
        out.extend_from_slice(&n.to_le_bytes());
    }

    fn decode(bytes: &[u8]) -> Option<Self> {
        let (&kind, rest) = bytes.split_first()?;
        let id = u64::from_le_bytes(rest.get(..8)?.try_into().ok()?);
        let n = u64::from_le_bytes(rest.get(8..)?.try_into().ok()?);
        match kind {
            0 => Some(Op::Add(id, n)),
            1 => Some(Op::Take(id, n)),
            _ => None,
        }
    }
}

/// A counter is a record of 8 bytes, little-endian, at the key of its id. A missing
/// record counts 0. Ids are `u64`, so no counter is a system key.
fn counter(s: &impl Snapshot, id: u64) -> Result<u64, Error> {
    let mut bytes = Vec::new();
    s.record(RecordKey::from_u128(id.into()))?.read_to_end(&mut bytes)?;
    match bytes.len() {
        0 => Ok(0),
        8 => Ok(u64::from_le_bytes(bytes.try_into().unwrap())),
        _ => Err(Error::Model(Box::new(Refused::NotACounter(id)))),
    }
}

/// Makes `op`'s change and answers whether its rule held; if not, nothing changed.
/// Written once: the client runs it on its transaction, the merge on the merged tree.
fn apply(e: &mut impl Edit, op: Op) -> Result<bool, Error> {
    let (id, value) = match op {
        Op::Add(id, n) => (id, counter(&*e, id)?.checked_add(n)),
        Op::Take(id, n) => (id, counter(&*e, id)?.checked_sub(n)),
    };
    let Some(value) = value else {
        return Ok(false);
    };
    e.put(RecordKey::from_u128(id.into()), &value.to_le_bytes())?;
    Ok(true)
}

/// The handle: a tree transaction, which the application never sees, and its log.
struct CountersTx {
    tx: Tx,
    log: Log<Op>,
}

/// A transaction on the head of a `counters` partition.
fn begin(db: &Partition) -> Result<CountersTx, Error> {
    if db.kind() != KIND {
        return Err(Error::Model(Box::new(Refused::WrongType(db.kind().into()))));
    }
    Ok(CountersTx { tx: db.begin()?, log: Log::new(LOG) })
}

impl CountersTx {
    /// The counter, with this transaction's changes.
    fn get(&self, id: u64) -> Result<u64, Error> {
        counter(&self.tx, id)
    }

    /// Adds `n`. False, and nothing changed, if the counter would overflow.
    fn add(&mut self, id: u64, n: u64) -> Result<bool, Error> {
        self.run(Op::Add(id, n))
    }

    /// Takes `n`. False, and nothing changed, if the counter holds less.
    fn take(&mut self, id: u64, n: u64) -> Result<bool, Error> {
        self.run(Op::Take(id, n))
    }

    /// Checks the rule against this transaction's tree, makes the change, logs it.
    fn run(&mut self, op: Op) -> Result<bool, Error> {
        if !apply(&mut self.tx, op)? {
            return Ok(false);
        }
        self.log.push(&mut self.tx, &op)?;
        Ok(true)
    }

    /// Writes the log, through the tree transaction's `Edit`, and commits.
    fn commit(mut self) -> Result<Head, Error> {
        if self.tx.has_pending() {
            self.log.finish(&mut self.tx)?;
        }
        self.tx.commit()
    }
}

/// The model, and its merge function.
struct Counters;

impl Model for Counters {
    const KIND: &'static str = KIND;

    fn merge_function<S: BlockStore + 'static>() -> Box<dyn MergeFunction<S>> {
        Box::new(Counters)
    }
}

impl<S: BlockStore> MergeFunction<S> for Counters {
    fn evaluate(&mut self, job: &Proposal, tree: &mut BTree<S>) -> Result<Decision, BTreeError> {
        Stop::into_decision(merge(&mut Merge::new(job, tree)))
    }
}

fn merge<S: BlockStore>(merge: &mut Merge<'_, S>) -> Result<Decision, Stop> {
    // On the head, the client's own checks ran against this same tree.
    if merge.job().base_is_head() {
        return Ok(Decision::Accept);
    }
    // Every key the client edited is a counter, which the replay makes again on the
    // head, or the log, which the replay stores. So nothing else needs merging.
    replay(merge, LOG, |merge, op: Op| {
        if !apply(merge, op)? {
            let (Op::Add(id, _) | Op::Take(id, _)) = op;
            return Err(Stop::Violation(id.to_le_bytes().to_vec()));
        }
        Ok(Replayed::Keep)
    })?;
    Ok(Decision::Merge)
}
```

Registering it, beside `named`:

```rust
use db::magoi::{LocalConfig, Magoi, TreeCaps};
use db::model;

let mut config = LocalConfig { registry: model::registry(), ..LocalConfig::default() };
model::register::<Counters>(&mut config.registry);
let magoi = Magoi::local("data", config)?;
magoi.create_partition("counters", KIND, TreeCaps::DEFAULT)?;
let db = magoi.partition("counters")?;
```

Two clients:

```rust
use db::magoi::CommitRejection;

let mut tx = begin(&db)?;
tx.add(1, 100)?;
tx.commit()?;

// Two clients begin from the same head, where counter 1 holds 100.
let (mut a, mut b) = (begin(&db)?, begin(&db)?);
assert!(a.take(1, 60)?);
assert!(b.add(1, 5)?);
a.commit()?;
b.commit()?;                                // merged: B's add replayed on A's head
assert_eq!(counter(&db.view()?, 1)?, 45);

let (mut a, mut b) = (begin(&db)?, begin(&db)?);
assert!(a.take(1, 30)?);
assert!(b.take(1, 30)?);                    // each saw 45
a.commit()?;
match b.commit() {
    // 15 less 30 is below 0: a violation, with the counter's id as the detail.
    Err(Error::Rejected { reason: CommitRejection::Conflict(detail), .. }) => {
        assert_eq!(detail, 1u64.to_le_bytes());
    }
    other => panic!("expected a violation, got {other:?}"),
}
assert_eq!(counter(&db.view()?, 1)?, 15);
```

Both of B's commits were built off the head, so the merge function ran: neither answer
is `Stale`, which a type the registry did not know would give. What the model shows:

- **The rule is written once.** `apply` runs over `Edit`: the handle checks it against
  its base, so a take of more than the counter holds returns `false` at once, and the
  replay checks it against the merged tree. In the merge, `?` turns the `Error` that
  `apply` returns into a `Stop`.
- **The actions are relative**, so B's add replays on a head it did not see. An entry
  that said "set to 105" would undo A's take.
- **The coverage rule holds without a write set.** The handle edits counters, which the
  replay makes again, and the log, which `replay` stores. A model that also let its
  clients edit records directly would declare them with `changes` and merge them with
  `check` and `apply`, as `named` does.
- **A violation names what failed**: the counter's id. A record that is not a counter
  is the model's own refusal on the client (`Error::Model`), and in the merge a
  violation with no detail, by `Stop`'s rule: run with such a record put on the head,
  the commit was rejected with an empty detail.
- **The log is the metadata.** The commit writes it with `Log::finish`, which puts it
  through the tree transaction's `Edit::put`, and removes it when nothing was logged.
  The merged entry's log is the proposal's, stored by `replay`.

### `named`, step by step

Its handle wraps `Partition::begin` as the counters' does, with the key rule (an edit
of a system key is refused) and the name calls. The name rules are written once, as
calls of the catalog's `CollatedStringSet` over `Edit`, and run by the client on its
tree and by the replay on the merged one.

Its commit: if nothing is pending, the tree transaction's commit, which sends nothing.
Otherwise: `log.finish`; `model::changes(&tx)`, without its four system keys (the
catalog is made again by the replay of the log); `Replaced` for the key of each name
deleted; the write set `put` at `named::WRITE_SET`; the base's index `put` at
`named::STAMP`; the tree transaction's commit.

Its merge function:

1. Reads the stamp from the proposal. One that is not the base's index is a conflict
   with no detail: the commit was not made through the handle.
2. Reads the write set from the proposal. One that does not decode is a conflict with
   no detail; one that names a system key is a conflict with that key.
3. On the head: `Accept`.
4. Replays the log on the merged tree's catalog. `Create` is a violation if the name is
   there, or its key holds a record in the head that the record-level merge does not
   decide (an earlier `Delete` of the same log removed it, or the write set declares
   the key and the head left the record as in the base); `Delete` if the name is
   missing; `Open` if the name is missing, and `Open` is dropped from the stored log.
5. `check`s the record changes, against the base, the head and the proposal.
6. `apply`s them, and stores the write set: taken from the proposal, or written again
   from `Landed` if a record was grafted; and takes the proposal's stamp.
7. `Merge`.
