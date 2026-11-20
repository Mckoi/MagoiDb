# Client guide: merge functions

A partition's *merge function* decides, for every commit, whether the client's new
version is accepted, merged with what others committed meanwhile, or rejected. It is
what makes a partition strict or loose. Read [`introduction.md`](introduction.md) and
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
- **It never reads the commits between the base and the head.** It compares the three
  trees directly, so its cost does not grow with how many commits went by.
- **It answers one of three things:**

| Answer | Effect | When |
| --- | --- | --- |
| Accept | The proposal's root becomes the head as it is. | Only when the base is still the head. |
| Merge | A tree the function built on the head becomes the head. | When others committed since the base, and the client's changes can be put on top of theirs. |
| Reject | Nothing is added. The client gets `Error::Rejected` with the reason. | When they cannot. |

Why the base is needed: where a record differs between the head and the proposal, only
the base tells whether the client changed it, someone else did, or both.

**The write set.** A function does not search the trees for what the client changed.
The client declares it, in a record inside the proposal at the system key `WRITE_SET`
(`u128::MAX`). The function reads the proposal's write set, and for each thing it names
compares the head with the base. The format belongs to the type. For `records` the
transaction writes it; applications never do.

## 2. The default: `HeadOnly`

Accept if the base is the head. Otherwise reject `Stale`.

- Every committed transaction saw every commit before it. The partition's history is
  exactly as if the transactions ran one after another.
- Any two transactions open at the same time that both write cannot both be added on
  their first attempt, whatever they touch. The loser runs again on the new head.
- It reads no write set, and the transaction writes none.
- Any type string that is not registered gets it. With the default configuration that
  means every type other than `"records"`.

Use it where rules span the whole partition and commits are not frequent, or as the
safe choice while a data model is still being worked out.

## 3. `records`

Type string `"records"`, the constant `RECORDS`. Registered by default. It treats each
record as a unit: transactions that change different records never conflict.

### The rules

A proposal built on the head is accepted. Otherwise, for each record the write set
names, the function looks at whether the head changed that record since the base:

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
- A `Conflict` carries the key of the first record that could not be merged, as 16
  bytes little-endian. A conflict with an empty detail means the write set could not be
  read, which a transaction of this API never causes.

```rust
match tx.commit() {
    Err(Error::Rejected { reason: CommitRejection::Conflict(detail), head }) => {
        if let Ok(bytes) = <[u8; 16]>::try_from(&detail[..]) {
            let key = RecordKey::from_u128(u128::from_le_bytes(bytes));
            // `key` was changed by a commit between this transaction's base and `head`.
        }
    }
    other => { /* ... */ }
}
```

### What that means for two clients

Both begin from the same head. A commits first, then B.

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

So a compaction never loses to appends that were committed while it ran, but an append
that was open while a compaction was committed runs again. Compact rarely, and from
one place.

### Explicit appends

An append merges only if the transaction made it as an *explicit append*:
`Tx::append`, `RecordMut::append`, or writes to an `Appender` (`Tx::appender`). Bytes
added at the end any other way (`insert` at the record's length, `Write` on a
`RecordMut` positioned at the end) are an ordinary change, and conflict.

A record that one transaction both appends to and changes in another way is Replaced.

Appends land in commit order. So where a transaction's bytes end up is known only once
it is committed. The write set of the committed entry says where:

```rust
use db::magoi::WRITE_SET;
use db::partition::merge::{Change, decode_write_set};

let mut tx = db1.begin()?;
tx.append(key, b"[entry]")?;
let head = tx.commit()?;

let view = db1.view_at(head.index)?;
let changes = decode_write_set(&view.get(WRITE_SET)?).expect("a records write set");
for (changed, change) in changes {
    if let (true, Change::Appended { from }) = (changed == key, change) {
        // This commit's bytes are at `from .. from + 7` in the record at `head`.
    }
}
```

All the bytes one transaction appended to a record stay together, in the order it
appended them.

### The write set of `records`

A sorted list of 25-byte entries, one for each record the commit changed:
`[key u128][kind u8][value u64]`, little-endian.

| Kind | `Change` | Value |
| --- | --- | --- |
| 0 | `Replaced` | 0 |
| 1 | `Appended { from }` | Where the appended bytes start: the record's length in the entry before. |
| 2 | `Compacted { upto }` | The record's length when it was compacted. |

- The transaction builds and writes it at commit. `put_system` is refused in a `records`
  partition, and every ordinary edit refuses a system key, so an application cannot
  write it by mistake.
- Every entry of the log carries the write set of the commit that made it, describing
  the difference from the entry before. After a merge the function writes it again, so
  that an append's `from` is where the bytes really landed.
- Any client can read it from a view or a transaction with `get(WRITE_SET)` and
  `db::partition::merge::decode_write_set`. It is a cheap way to see what a commit
  changed. An entry added when a primary takes over repeats the tree before it, write
  set included.

### What `records` does not do

- **It does not check reads.** A transaction that reads record 1 and writes record 2 is
  merged even if another commit changed record 1 meanwhile. If a decision rests on a
  record, change that record in the same transaction (rewrite it, even with the same
  bytes), so that a change by someone else is a conflict. This cannot guard a record
  that is missing: removing a missing record changes nothing and declares nothing, so
  a decision that rests on a key being absent is not protected if another commit
  creates it. Create the record in the same transaction, or use a stricter type.
- **It enforces no rule between records**: no uniqueness beyond the key itself, no
  totals, no references.
- **It does not merge inside a record**, apart from appends and compactions. Two
  clients editing different parts of one record conflict. Data that different clients
  change independently belongs in different records.
- **It trusts the write set.** With this API the transaction writes it, so it is
  right.

## 4. A type of your own

When neither fits, write a function. It needs three parts: the function, its
registration, and a client that declares its changes.

### The function

Implement `db::partition::MergeFunction`. This example is a type whose commits may only
create records, never change or remove one. Its write set is the keys the commit
created, 16 bytes each.

```rust
use db::block_store::BlockStore;
use db::btree::{BTree, BTreeError};
use db::magoi::{CommitRejection, RecordKey, WRITE_SET};
use db::partition::merge::is_system_key;
use db::partition::{Decision, MergeFunction, Proposal};

struct InsertOnly;

fn conflict(key: RecordKey) -> Decision {
    Decision::Reject(CommitRejection::Conflict(key.as_u128().to_le_bytes().to_vec()))
}

impl<S: BlockStore> MergeFunction<S> for InsertOnly {
    fn evaluate(&mut self, job: &Proposal, tree: &mut BTree<S>) -> Result<Decision, BTreeError> {
        // What the client says it changed.
        let len = tree.record_len_at(job.proposal, WRITE_SET)?;
        let bytes = tree.read_at(job.proposal, WRITE_SET, 0, len)?;
        if bytes.len() % 16 != 0 {
            return Ok(Decision::Reject(CommitRejection::Conflict(Vec::new())));
        }
        let keys: Vec<RecordKey> = bytes
            .chunks_exact(16)
            .map(|c| RecordKey::from_u128(u128::from_le_bytes(c.try_into().unwrap())))
            .collect();
        // The type's rule, checked against the head on every commit.
        for &key in &keys {
            if is_system_key(key) || tree.record_len_at(job.head.1, key)? != 0 {
                return Ok(conflict(key));
            }
        }
        if job.base_is_head() {
            return Ok(Decision::Accept);
        }
        // Others committed since the base: put this commit's records on the head.
        for &key in &keys {
            tree.clone_record(job.proposal, key)?;
        }
        tree.clone_record(job.proposal, WRITE_SET)?;
        Ok(Decision::Merge)
    }
}
```

What the function is given:

- `job.base`, `job.head`: each an entry's index and its `Snapshot`. `job.proposal`: the
  client's `Snapshot`. `job.base_is_head()` tells whether anything was committed since
  the base.
- `tree`: a `BTree` open at the head. Read any of the three versions through it with the
  `_at` calls: `read_at`, `record_len_at`, `next_key_after_at`, `same_record_at`,
  `same_prefix_at`. To merge, edit it.

The calls that make merging cheap, because they read no record data:

| Call | What it does |
| --- | --- |
| `same_record_at(a, b, key)` | Whether a record is stored the same in two versions. The test for "did the head change it since the base". |
| `same_prefix_at(a, b, key, len)` | The same for a record's first `len` bytes. |
| `clone_record(from, key)` | Makes the record in `tree` the same as in another version, or removes it if it is missing there. |
| `clone_suffix(from, key, offset)` | Puts another version's bytes from `offset` on after the record's end in `tree`. |

Ordinary edits (`write`, `replace`, `append`) work too, for a function that applies the
client's change to the head again.

### The contract

1. **Accept only when `job.base_is_head()`.** Accepting an older base would drop
   everything committed since. The worker refuses it and treats it as a failure.
2. **To merge, leave `tree` holding the result and return `Merge`.** The worker stores
   it. The tree starts at the head, so everything the function does not touch stays as
   others committed it.
3. **Put the commit's write set on the merged tree** (`clone_record(job.proposal,
   WRITE_SET)`), so each entry's write set describes the commit that made it.
4. **A reject or an error after edits is harmless.** The worker throws the tree's
   changes away after every job. Checking everything before the first edit, as
   `records` does, is still the cheaper order.
5. **Run the type's rules even when the base is the head.** The function is called on
   every commit so that it can.
6. **Reject what can never pass; return `Err` only for real failures.** A reject is a
   final answer. An `Err`, a panic, or running past `evaluate_timeout` (30 seconds by
   default) is answered `Unavailable`, which the client sends again until
   `commit_timeout`, and then reports `InDoubt`. A function that fails the same way
   every time makes every such `commit` hang for a minute, and a `transact` for two,
   since it resumes once.
7. **A reject's `Conflict` detail is at most 1,024 bytes**, and means whatever the type
   says.
8. **The function believes the write set.** A change the client makes and does not
   declare is published by an accept and dropped without notice by a merge. The client
   code of the type must declare everything.
9. **Refuse system keys named as data** in the write set, as `records` and the example
   do.
10. **Keep it cheap.** Every commit to the partition waits for it. Compare with
    `same_record_at`, and avoid reading records whole.

The function may keep state between commits (`&mut self`), such as a parsed schema.
Each partition gets its own instance, made by the factory given to the registry. It
must be `Send`, and generic over the store (`S: BlockStore`).

### Registering it

The registry is part of the system's configuration, set before the system starts:

```rust
use db::magoi::{LocalConfig, Magoi, TreeCaps};

let mut config = LocalConfig::default();          // already knows "records"
config.registry.register("insert-only", || Box::new(InsertOnly));
let magoi = Magoi::local("data", config)?;
magoi.create_partition("events", "insert-only", TreeCaps::DEFAULT)?;
```

Every start of the system must register the same functions. A partition whose type is
not registered in this run is handled by `HeadOnly`, silently.

### The client side

The transaction writes no write set for a type of your own. The application declares
its changes with `put_system`, before `commit`:

```rust
let events = magoi.partition("events")?;
let key = RecordKey::from_u128(2);
events.transact(|tx| {
    tx.put(key, b"second")?;
    tx.put_system(WRITE_SET, &key.as_u128().to_le_bytes())?;
    Ok::<_, Error>(())
})?;
```

- `put_system` replaces a whole system record. It accepts only system keys.
- Wrap this in a function of the application's, so that no caller can edit a record
  without declaring it.
- Other system keys are free for the type's own bookkeeping, such as a schema or a read
  set for a function that checks reads.
- If the function rejects for a reason that will never pass, as `InsertOnly` does for a
  key that exists, `transact` still tries all its attempts before it returns the
  conflict. Check in the closure first and return an error of your own.
