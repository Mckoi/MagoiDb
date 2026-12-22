# Client Guide: Merge Functions and Data Models

A partition's *merge function* decides, on every commit, whether a client's proposed version is accepted as-is, merged with commits that landed concurrently, or rejected. It controls the concurrency and isolation semantics of the partition. A *data model* owns a partition type: it supplies both the merge function and the client handle that applications use.

This guide covers the default merge function (`HeadOnly`), the reference data model (`named`), and how to build a custom data model using `magoidb::model`. Read [`introduction.md`](introduction.md) and [`transactions.md`](transactions.md) first.

## 1. What a merge function is

- **Selected by partition type.** The partition's type string is supplied to `create_partition` and cannot be changed afterward. Partition servers maintain a registry mapping type strings to merge functions. Any unregistered type defaults to `HeadOnly`.
- **Serialized on the primary.** The merge function runs on the partition's primary for every commit, evaluating one commit at a time.
- **Operates on three versions:**
  - **Base**: the committed version from which the client's transaction started.
  - **Head**: the most recently committed version on the partition, which may be newer than the base.
  - **Proposal**: the new version produced by the client's transaction.
- **Compares trees directly.** By comparing the three tree versions directly, merge cost does not grow with the number of intervening commits. A merge function can also inspect intermediate log entries between base and head via roots carried in the merge job, up to the partition server's `max_between` limit (`4,096` by default). Most merge functions never read intermediate entries; `tables` does so to catch up an index being built concurrently with other writers.
- **Returns one of three decisions:**

| Decision | Effect | When used |
| --- | --- | --- |
| `Accept` | The proposal's root becomes the new head unchanged. | Only when `base` is still equal to `head`. |
| `Merge` | A new tree constructed by the merge function on top of `head` becomes the new head. | When other commits landed since `base` and the client's changes can be applied on top of them. |
| `Reject` | Nothing is committed. The client receives `Error::Rejected` with the rejection reason. | When the client's changes cannot be reconciled with `head`. |

**Why the base version is required:** When a record differs between `head` and `proposal`, comparing against `base` is the only way to determine whether the client modified the record, another transaction modified it, or both did.

**Commit metadata:** A merge function does not scan entire trees to discover what a client changed. Instead, the data model's client handle declares its changes in dedicated system-key records within the proposal, and the merge function reads those records. For example, `named` stores three metadata records:

- **Write set** at `named::WRITE_SET` (`u128::MAX`): the records modified by the commit and how each was changed.
- **Operation log** at `named::LOG` (`u128::MAX - 1`): the name catalog operations performed by the commit.
- **Stamp** at `named::STAMP` (`u128::MAX - 3`): the log index of the base entry the commit was built on.

Each model owns its metadata format. The handle writes metadata automatically; application code never writes it directly. Because a proposal starts as a copy of its base tree, any metadata record the commit does not overwrite retains the base entry's value. `named` uses the stamp to distinguish commits created through its handle from commits created without it.

## 2. The default: `HeadOnly`

`HeadOnly` accepts a commit if and only if `base` equals `head`. Otherwise, it rejects the commit with `CommitRejection::Stale`.

- **Strict serializability:** Every committed transaction observed all commits before it; the partition's history is equivalent to running transactions sequentially.
- **No concurrent write merging:** If two transactions run concurrently and both modify the partition, at most one can commit on its first attempt, regardless of which records they touch. The second must retry on the new head.
- **No metadata:** `HeadOnly` reads no metadata records.
- **Fallback for unregistered types:** Any partition type not present in the server's registry uses `HeadOnly`. With `magoidb::model::registry()`, that means every type other than `"named"` and `"tables"`. With the empty registry of `LocalConfig::default()`, every type—including `"named"`—falls back to `HeadOnly`.

Use `HeadOnly` when invariants span the entire partition and commit rates are low, or as a safe default while developing a custom data model.

## 3. `named`

The reference data model `named` (type string `"named"`, constant `named::KIND`, registered in `magoidb::model::registry()`) has two parts:

1. **Per-record merging by key**, so transactions that modify different records never conflict.
2. **A catalog of names** mapped onto records, whose invariants are re-checked against the head during merge.

### Records

If a proposal is built directly on `head`, it is accepted as-is (after metadata validation). Otherwise, after replaying the name operation log (see [Names](#names)), the merge function checks each record listed in the write set to see whether `head` modified that record since `base`:

| Commit's change to the record | Record unchanged in `head` | Record changed in `head` |
| --- | --- | --- |
| **Replaced** (any ordinary edit) | Takes the proposal's record. | `Conflict` |
| **Appended** (explicit appends only) | Takes the proposal's record. | Merged if `head` preserved the base record's bytes in the same storage layout: the commit's appended bytes are placed after `head`'s bytes. Otherwise `Conflict`. |
| **Compacted** (`compact` only) | Takes the proposal's record. | Merged if `head` preserved the base record's bytes in the same storage layout: the compacted record is taken and the bytes `head` appended follow it. Otherwise `Conflict`. |

- **Storage-layout preservation:** "Preserved in the same storage layout" refers to how the bytes are stored (the same underlying B-tree leaves and holes), not merely byte-for-byte equality. Explicit appends by other transactions always preserve the storage layout of earlier bytes. Replacements, in-place edits, removals, and compactions rewrite storage and do not preserve it, even when the resulting bytes are identical.
- **All-or-nothing evaluation:** Every record in the write set is checked before any change is applied. A single conflict rejects the entire commit; a commit is never partially applied.
- **Untouched records:** Any record not modified by this commit is kept from `head`, so the merged tree combines concurrent commits' changes with this commit's changes.
- **What counts as a change:** Writing a record again counts as a change even if the bytes are identical (for example, calling `put` with the record's existing content).
- **Conflict detail:** A record conflict carries the 16-byte little-endian `RecordKey` of the first conflicting record. A `Conflict` with an empty detail indicates that the commit's metadata could not be decoded or its stamp did not match—a condition that transactions made through the `named` handle never cause.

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

The name catalog is stored in a single record at `named::CATALOG` (`u128::MAX - 2`) as a `CollatedStringSet` in byte order ([`collections.md`](collections.md)). Each named record lives at the hash key `named::key_of(name)`, so the catalog stores only the names themselves.

| Call | Client behavior | Logged entry | Merge behavior on `head` |
| --- | --- | --- | --- |
| `create(name)` | Fails with `Exists` if the name is in the catalog or its key already holds a record. | `Create` | `Conflict` if the name exists in `head`, or if its key holds a record in `head` that record-level merging does not resolve (see below). |
| `open(name)` | Fails with `Missing` if the name is not in the catalog. | `Open` (assertion) | `Conflict` if the name is missing in `head`. Stripped from the stored log on merge. |
| `lookup(name)` | Returns `None` if the name is not in the catalog. | None | None |
| `delete_name(name)` | Fails with `Missing` if the name is not in the catalog. Also removes the record. | `Delete`, plus the record's key declared as `Replaced` in the write set. | `Conflict` if the name is missing in `head`. The record is merged like any other write-set entry. |
| `names(from)` | Iterates catalog names in byte order starting from `from`. | None | None |

- **Replay order and detail format:** The merge function replays the operation log before checking records, so a name violation is always reported ahead of a record conflict. The conflict detail is the encoded log entry `[kind u8][name]`, where `kind` is `0` for `create`, `1` for `delete_name`, and `2` for `open`. Because a name is at most `1,023` bytes (`named::MAX_NAME`), the detail always fits within the `1,024`-byte limit. Note that a 15-byte name produces a 16-byte detail—the same length as a `RecordKey`. Only a transaction that logged no name operations can unconditionally interpret a 16-byte detail as a record key.
- **No replay on the head:** When `base` equals `head`, the operation log is not replayed because the client's own checks already ran against the same tree.
- **Existing record at a created name's key:** During merge, a record already present at `key_of(name)` in `head` does not fail `Create` if record-level merging will decide that key's fate—specifically, if an earlier `Delete` in the same transaction's log removed that name, or if the transaction declared that key in its write set (for example, it removed an unnamed record before creating the name) and `head` left that record unchanged from `base`. In those cases, the transaction owns the key; if `head` modified the record concurrently, the commit fails as a record conflict instead.
- **Interrupted name calls:** If a name operation fails partway through due to a block read or write error, the catalog may have been modified without its corresponding log entry. The handle marks the transaction as interrupted and refuses to commit (`named::Error::Interrupted`). Logical refusals (`Exists`, `Missing`) modify nothing and leave the transaction usable.
- **Deleting an empty named record:** `delete_name` declares the record's key as `Replaced` even when the record was empty. This ensures a concurrent append to that record conflicts rather than silently leaving an unnamed record behind.
- **`open` vs. `lookup`:** `open` logs an assertion that the name still exists at merge time. `lookup` logs nothing: if another client deletes a name whose record was empty, a concurrent transaction that used `lookup` and appended to that record will merge and leave behind an unnamed record.
- **Stored operation log:** Each commit log entry stores the operation log of the commit that created it—verbatim if accepted on the head, or with `Open` assertions removed if merged. A commit that logged no name operations leaves no log record.

### What that means for two clients

In every row below, clients A and B start from the same head on a `named` partition. Client A commits first, followed by client B. Every row has been verified against a live `named` partition.

| Client A does | Client B does | Result of B's commit |
| --- | --- | --- |
| `put(1, ..)` | `put(2, ..)` | Merged. The new head contains both writes. |
| `put(1, ..)` | `put(1, ..)` | `Conflict` on record 1. |
| `put(1, ..)` | Reads record 1 only; `put(2, ..)` | Merged. Reads are not checked for conflicts. |
| `append(3, a)` | `append(3, b)` | Merged. Record 3 ends with `a` followed by `b`. |
| `put(3, ..)` on an existing record | `append(3, b)` | `Conflict` on record 3. |
| `put(3, x)`, creating record 3 | `append(3, b)` | Merged. Record 3 contains `x` followed by `b`: B appended to an empty record in its base, and the empty prefix matches. |
| `insert(3, ..)` at the end of record 3 | `append(3, b)` | `Conflict` on record 3 (as a rule). A's write was not an explicit append. |
| `append(3, a)` | `put(3, ..)` | `Conflict` on record 3. |
| `append(3, a)` | `compact(3)` | Merged. The compacted bytes are followed by `a`. |
| `compact(3)` | `append(3, b)` | `Conflict` on record 3. Retrying B's append on the new head succeeds. |
| `remove(1)` | `put(1, ..)` | `Conflict` on record 1. |
| `create("x")` | `create("y")` | Merged. Both names exist. |
| `create("x")` | `create("x")` | `Conflict`, detail `[0]x`: `"x"` already exists. |
| `delete_name("x")` | `delete_name("x")` | `Conflict`, detail `[1]x`: `"x"` is missing. |
| `delete_name("x")` | `open("x")`, then appends to its record | `Conflict`, detail `[2]x`: `"x"` is missing (from the `Open` assertion, reported ahead of the record conflict). |
| `delete_name("x")` (record is empty) | `lookup("x")`, then appends to its record | Merged. The record now exists without a name. Subsequent `create("x")` calls fail (because the key holds a record) until a transaction removes the record by key and recreates the name. |
| `delete_name("x")` (record is non-empty) | `lookup("x")`, then appends to its record | `Conflict` on `"x"`'s record. |
| Modifies `"x"`'s record | `delete_name("x")` | `Conflict` on `"x"`'s record. |
| Appends to `"x"`'s record (which was empty) | `delete_name("x")` | `Conflict` on `"x"`'s record. Even though `delete_name` removed an empty record, it still declared the key. |
| Appends to `"x"`'s record | `delete_name("x")`, then `create("x")` | `Conflict` on `"x"`'s record. |
| Appends to `"x"`'s record | Appends to `"x"`'s record | Merged. Both appends are present in commit order. |
| Modifies an unnamed record | `create("x")` | Merged. |
| Modifies an unnamed record | `delete_name("x")`, then `create("x")` | Merged. |

Notice the asymmetry between compaction and appends: a compaction never loses to appends committed while it ran, whereas an append that was open while a compaction committed conflicts and must retry. Run compactions infrequently and from a single coordinator.

### Explicit appends

An append merges only when performed as an *explicit append*—via `append`, `RecordMut::append`, or writes through an `Appender` (`appender`). Appending bytes at the end of a record by any other method (such as `insert` at the record's current length, or `Write` on a `RecordMut` seeked to the end) is treated as an ordinary replacement and conflicts with concurrent edits.

If a single transaction both appends to a record and modifies that same record in any other way, the record's change is classified as `Replaced`.

Because concurrent appends land in commit order, the final byte offset of a transaction's appended bytes is known only after commit. Read the committed entry's write set to find where the bytes landed:

```rust
use magoidb::model::{Change, decode_write_set};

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

All bytes appended to a record within a single transaction stay contiguous, in the order they were appended.

### The write set of `named`

The write set is a sorted list of 25-byte little-endian entries, one per modified record: `[key u128][kind u8][value u64]`.

| Kind | `Change` variant | Value |
| --- | --- | --- |
| `0` | `Replaced` | `0` |
| `1` | `Appended { from }` | Starting byte offset of the appended bytes (the record's length in the preceding entry). |
| `2` | `Compacted { upto }` | Length of the record when it was compacted. |

- **Built at commit:** The handle builds and writes the write set at commit time from the transaction's edit log, excluding its four system keys (`WRITE_SET`, `LOG`, `CATALOG`, and `STAMP`) and adding `Replaced` for the key of each deleted name. The handle rejects any direct edit to a system key so application code cannot overwrite metadata accidentally.
- **Updated on graft:** Every commit log entry carries the write set describing its diff from the entry immediately before it. If a merge grafts one or more records, the merge function rewrites the write set so that each grafted append's `from` reflects the actual offset where its bytes landed.
- **Readable by clients:** Any client can inspect a commit's write set from a view or transaction via `get(named::WRITE_SET)` and `magoidb::model::decode_write_set`. Note that a no-op entry added during primary failover repeats the previous tree verbatim, including its write set.

### What `named` does not do

- **No read-set conflict detection (except `open`):** A transaction that reads record 1 and writes record 2 merges cleanly even if another commit modified record 1 in the meantime. If a write depends on the contents of an existing record, rewrite that record in the same transaction (even with its existing bytes) so concurrent edits trigger a conflict. This technique cannot guard a *missing* record, because removing an already-missing record is a no-op and declares nothing. To guard against a key being concurrently created, either create the record in the same transaction, use a name (`create` conflicts if another commit creates the same name), or use a stricter merge function.
- **No cross-record invariants beyond names:** `named` does not enforce secondary uniqueness, totals, or referential integrity across records.
- **No intra-record merging beyond appends and compactions:** Two clients editing different byte ranges of the same record conflict. Data that different clients update independently should live in separate records.
- **Rejects commits made without its handle:** A bare `engine::Tx` writes no metadata, leaving the proposal with its base entry's stamp, write set, and log. Because the stamp does not match the proposal's base index, `named`'s merge function rejects the commit both on and off the head ([`introduction.md`](introduction.md), section 4). Any commit that explicitly writes a matching stamp is trusted just like the handle.
- **Does not bind a name's key exclusively to name calls:** The record at `key_of("x")` is an ordinary key. If client A calls `create("x")` and client B concurrently writes directly to `key_of("x")` without using the name API, B's commit merges and `"x"` points to B's bytes. In the reverse order, `create("x")` is rejected because the key already holds a record. Always access named records through name calls.

## 4. Writing a data model

When neither `HeadOnly` nor `named` fits your requirements, write a custom data model consisting of a type string, a merge function registered under that type string, and a client handle. The `magoidb::model` library provides the shared building blocks. Custom models use only public APIs and compile outside the `magoidb` crate, as the worked example below demonstrates.

*Verification note:* The following were compiled and run outside the crate on a local system: the worked `Counters` model below; a key-based record model using `changes`, `encode_write_set`, `check`, `apply`, `Landed`, and `take` (verifying two merged appends with updated `from` offsets, and two conflicting `put`s returning the record key); `push` rejecting entries over `MAX_LOG_ENTRY`; and (on 4 December 2026) the cancellable `Notes` search model. `unchanged`, `graft`, `check_one`, and `tree` were compile-checked only, and `unchanged_range` and `take_range` are documented from the crate tests. `Replayed::Replace`, `Replayed::Drop`, details exceeding `1,024` bytes, and replays exceeding `evaluate_timeout` were not run separately for this guide and are documented from the rustdoc and crate tests.

| Provided by `magoidb::model` | Provided by your model |
| --- | --- |
| Unified read/write traits across client and merge: `Snapshot`, `Edit`, `Merge`, and `At` | Client handle, public API, and `commit` implementation |
| Record-level merge primitives, append grafting, and write-set encoding | Key layout and which keys participate in record-level merging |
| Operation log container (`Log<E>`) and replay loop (`replay`) | Log entry type and encoding, replay actions/assertions, and violation rules |
| `Stop`, converting model errors into merge decisions | Violation detail encoding |
| Retry backoff utilities ([`transactions.md`](transactions.md), section 7) | Retry policy (whether and when to retry commits) |
| `Model`, `register`, and `registry` | Type string (`KIND`) |

### One interface on both sides

Model logic that runs on the client and again during merge is written generically against `Snapshot` and `Edit` ([`introduction.md`](introduction.md), section 4). On the client, these traits are implemented by the underlying tree transaction `engine::Tx` (obtained from `Partition::begin`, which allows any key and knows nothing about model rules). In the merge function, they are implemented by `Merge`. Writing domain logic once against these traits lets the client validate against its base and the merge function validate against the head.

A merge function wraps its inputs using `Merge::new(job, tree)`:

- **`merge.base()`, `merge.head()`, and `merge.proposal()`**: Each returns an `At`, which implements `Snapshot` for that stored tree version. `At` also provides `same_record(&other, key)` and `same_prefix(&other, key, len)`—structural checks that compare whether two versions share the same B-tree leaves and holes without reading record data—as well as `snapshot()`.
- **`Merge` as `Snapshot` and `Edit`**: Reading through `Merge` itself sees the merged tree as modified so far (`head` plus any edits applied during this merge), which is what invariants must be checked against. As an `Edit`, `Merge` permits writes to any key.
- **`merge.job()`**: Returns `&Proposal`, containing `base` and `head` (each an index and tree version), `proposal`, and `between`—the versions of entries after `base` and before `head`, oldest first, omitting any entry whose root equals the preceding entry's root (such as no-op failover entries), or `None` if more entries intervened than the server's `max_between` limit. `job().base_is_head()` reports whether any commits landed since `base`.
- **`merge.between()`**: Returns `Option<Vec<At<'_, S>>>` containing an `At` for each distinct intermediate entry followed by `head`, oldest first (or `None` when `job.between` is `None`). `model::read_log(&at, key, f)` streams a log at any `At` in 64 KiB chunks (matching `replay`), invoking `f` per entry; a malformed log is treated as a violation with an empty detail. Because reading intermediate logs scales with the number of intervening commits, a merge function that inspects them must bound its work and return well before `evaluate_timeout` (merge functions have no clock).
- **Zero-copy record helpers:**
  - `merge.unchanged(key)`: returns whether `head` left the record identical to `base`.
  - `merge.take(key)`: copies the proposal's record into the merged tree by grafting (removing it if absent in the proposal).
  - `merge.unchanged_range(from..=to)`: returns whether `head` left every record in a range of keys as it was in `base`. Its cost follows what the two versions do not share, not the length of the range.
  - `merge.take_range(from..=to)`: does `take` for each record in the range that differs between `base` and the proposal. Check `unchanged_range` first: a record that `head` changed and the proposal also changed becomes the proposal's.
  - `merge.graft(from, key, offset)`: appends version `from`'s record starting at `offset` to the end of the merged record.
  - None of these methods reads record data.
- **`merge.tree()`**: Exposes the underlying `&mut BTree<S>` for operations not wrapped by `Merge`.

**Borrowing rules:** An `At` borrows the `Merge`, so a merge function reads from a version, drops the `At`, and then edits `Merge`. Because read helpers return owned bytes, no data is lost. `At`'s `record`, `record_from`, `len`, and `keys` methods borrow the `Merge` rather than the `At` temporary itself, so `let mut record = merge.head().record(key)?;` compiles and can be held in a local variable until the next mutation.

### Record-level merges

`magoidb::model` exposes the record-level merge rules from section 3 as key-agnostic library calls:

- **Client side:** `model::changes(&tx)` converts the tree transaction's edit log (`Tx::edits()`) into `(RecordKey, Change)` pairs: `Replaced` for general edits, `Appended { from }` for explicit appends, and `Compacted { upto }` for compactions (with lengths from `base`). `encode_write_set` and `decode_write_set` implement the binary format from section 3. The model chooses which key stores the write set.
- **Merge check:** `merge.check(&changes)` evaluates all changes against `base`, `head`, and `proposal` (never reading the merged tree and making no edits), returning either a `Vec<Step>` or the first conflicting record as `Stop::conflict(key)`. Use `merge.check_one(key, change)` when different keys follow different merge rules.
- **Merge apply:** `merge.apply(&changes, &steps)` executes the record clones and grafts and returns a `Landed` struct containing:
  - `changes`: the resulting changes with each grafted append's `from` updated to the byte offset where its bytes actually landed in `head`.
  - `grafted`: whether any record was grafted. If `false`, the proposal's write set is already accurate for the merged entry and can be copied with `merge.take`. If `true`, re-encode and write `landed.changes` so the merged entry's write set reflects its true diff from `head`.
- **Append semantics:** The same rules from section 3 apply: only explicit appends merge; mixing an append with another edit to the same record in one transaction produces `Replaced`; landing offsets are known only from the committed head; and an append open during a concurrent compaction conflicts.

### The operation log

Models that require semantics beyond record-level merging log their operations during the transaction and replay them on `head` during merge.

- **Entry type and wire format:** Define an entry type implementing `Entry` (`encode` and `decode`, returning `None` for invalid bytes). Each entry is either an *action* (mutates state during replay) or an *assertion* (checks an invariant without mutating). The log record stores entries back-to-back as `[length u32][bytes]` (little-endian). The library never inspects entry payloads. Each entry is limited to `64 KiB` (`MAX_LOG_ENTRY`).
- **Client side (`Log<E>`):** Create one `Log<E>` per transaction via `Log::new(key)`. Call `push(&mut edit, &entry)` for each entry, and call `finish(&mut edit)` at commit time whenever the transaction has pending changes.
  - `push` rejects entries exceeding `MAX_LOG_ENTRY` with `EntryTooLong` (wrapped in `Error::Model`).
  - Long logs are flushed to the log record in 64 KiB chunks as they grow rather than buffered in memory alongside the tree.
  - Calling `finish` when nothing was pushed removes the log record so the commit does not inherit the previous entry's log.
- **Merge side (`replay`):** `replay(&mut merge, key, apply)` streams the proposal's log in chunks of up to 64 KiB, drops each read handle before invoking `apply(&mut merge, entry)` in order (leaving `merge` free for edits), and passes `merge` so `apply` can mutate the merged tree while reading `base`, `head`, and `proposal`.
  - `apply` returns a `Replayed` directive telling `replay` what to store in the merged log: `Replayed::Keep` (keep the original entry), `Replayed::Replace(entry)` (substitute a new entry, such as an ID assigned during merge), or `Replayed::Drop` (omit the entry, e.g. assertions that need not be retained).
  - Returning `Err(Stop)` from `apply` aborts replay immediately.
- **Merged log persistence:** `replay` writes the merged log automatically. If every entry returns `Keep`, `replay` grafts the proposal's log record directly. At the first `Replace` or `Drop`, it grafts the prefix up to that entry and appends the remaining entries in chunks. If the proposal has no log record, `replay` clears any log record that `head` had. A log that fails to decode (corrupt framing, length exceeding `MAX_LOG_ENTRY`, truncated entry, or `decode` returning `None`) is a violation with an empty detail.

**The coverage rule:** When merging off the head, every key edited by the transaction must fall into one of three categories:

1. The model's own metadata (log, write set, stamp, etc.), written explicitly by the merge function.
2. A record reconstructed on `head` by replaying the operation log.
3. A record declared in the write set and merged with `check` and `apply`.

Any edited key that falls outside these three categories is silently dropped from the merged tree. Because `Tx::edits()` lists every key modified by the transaction, a model's `commit` typically starts from `model::changes(&tx)`, filters out categories 1 and 2, and declares the rest (as `named` does). The library cannot enforce coverage automatically; your model's test suite must verify it.

**Three rules for log-based models** (also not enforced by the library):

- **Explicitly declare keys when relying on absence or emptiness.** Removing a missing record is a no-op and does not appear in `Tx::edits()`. If left undeclared, the action will merge past another client's concurrent write to that record (this is why `named::Tx::delete_name` explicitly declares the record's key).
- **Avoid key collisions for client-allocated keys.** If two concurrent clients allocate sequential IDs from a shared counter record, they will conflict on that counter. Using content hashes (like `named::key_of`) or random 128-bit keys eliminates collisions without needing ID renumbering during merge.
- **Make actions relative to the head.** An action must replay correctly on a tree state the client never saw. "Add 5" replays safely; "set to 105" (computed from reading 100 on the client) silently overwrites concurrent changes. When an operation cannot be made relative, log an assertion alongside it.

**Replay cost:** Replay executes on the partition's single merge worker, which processes one commit at a time while all other commits wait. A log too large to replay within `evaluate_timeout` (`30` seconds by default) can only commit when `base` equals `head` (where replay is skipped). The library imposes no hard limit on total log length.

### Failures and rejections: `Stop`

Model code returns `engine::Error`, whereas `MergeFunction::evaluate` returns `Result<Decision, BTreeError>`. `Stop` bridges the two under a single rule: **only a block store failure is a transient failure.**

- **`Stop::Failed(err)`**: A transient block store error that a retry might overcome. Only `engine::Error::Tree(BTreeError::Store(_))` maps to `Stop::Failed`.
- **`Stop::Violation(detail)`**: A deterministic rejection—the commit can never succeed on this head. Models construct `Stop::Violation` for domain rule failures with model-defined detail bytes. Using `?` converts every other error into a `Stop::Violation` with an empty detail: all non-`Store` `BTreeError` variants (out of bounds, too large, corrupt), unmapped `Error::Model` values, other `engine::Error` variants, and `collections::Error` variants other than `Engine` (a malformed record on `head` fails identically on every attempt; `collections::Error::Engine` delegates to its inner `engine::Error`).
- **`Stop::conflict(key)`**: Constructs a record-conflict `Stop::Violation` with the 16-byte little-endian `RecordKey` as the detail (matching `Merge::check`).
- **`Stop::into_decision(result)`**: Converts `Result<Decision, Stop>` into `Result<Decision, BTreeError>`. It passes `Ok(decision)` through, converts `Err(Stop::Violation(detail))` to `Ok(Decision::Reject(CommitRejection::Conflict(detail)))`, and converts `Err(Stop::Failed(err))` to `Err(err)`. If `detail` exceeds `1,024` bytes (`magoidb::wire::partition::MAX_DETAIL`), it cannot be transmitted to the client, so `into_decision` replaces it with an empty detail and triggers a debug assertion.

**Why deterministic errors must be rejections:** If `evaluate` returns `Err`, panics, or exceeds `evaluate_timeout`, the partition server replies `Unavailable`. The client retries automatically until `commit_timeout` (`60` seconds by default) and then reports `InDoubt` (and `resume` retries again). Turning a deterministic error into a failure would stall every such commit for a full minute before ending in `InDoubt`, even though it could never succeed. Anything that fails identically on every attempt must be a `Stop::Violation`.

### The contract

Every merge function must uphold these ten rules:

1. **Return `Accept` only when `job.base_is_head()`.** Accepting a proposal built on an older base would discard all commits since that base. The merge worker rejects such an `Accept` and treats it as a failure.
2. **Leave the merged result in `tree` and return `Merge`.** The merge worker persists the tree. Because `tree` starts at `head`, any record the merge function does not modify remains as other clients committed it.
3. **Write the commit's metadata onto the merged tree** so every log entry's metadata describes the commit that created it (`replay` persists the log; the write set is taken via `merge.take` or rewritten from `Landed`).
4. **Partial edits before a rejection or error are harmless.** The merge worker discards uncommitted tree edits after every job.
5. **Fast-path acceptance on the head is optional.** Because the client's checks ran against the same tree when `base` equals `head`, a model may accept immediately (as `named` does). A model that does not fully trust clients may still validate on the head—`evaluate` is called on every commit.
6. **Reject deterministic errors; fail only on block store errors** (see [Failures and rejections: `Stop`](#failures-and-rejections-stop)).
7. **Keep rejection details within `1,024` bytes.** Their encoding is defined by the model.
8. **Enforce the coverage rule in the handle.** The merge function trusts the proposal's metadata. Any edit the handle fails to declare will be published on `Accept` and silently dropped on `Merge`. The handle must declare all edits and must be the only way applications access the underlying tree transaction.
9. **Reject system keys named as user data** in a write set, as `named` does.
10. **Keep evaluation fast.** Every commit to the partition waits for the single merge worker. Prefer structural checks like `same_record` and avoid reading full records whenever possible.

A merge function may hold mutable state across commits (`&mut self`), such as a cached parsed schema. Each partition receives its own instance from the registry factory. The merge function type must be `Send` and generic over the block store (`S: BlockStore`).

### Stopping a call

A model with long-running operations can support cancellation from another thread using the `StopFlag` attached to the underlying `engine::Tx` ([`introduction.md`](introduction.md), section 4). The B-tree checks this flag on every block read and edit, failing immediately with `Error::Tree(BTreeError::Stopped)` once set:

```rust
use magoidb::engine::{BTreeError, Error, RecordKey, StopFlag, StopReason, Tx};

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

Higher-level cancellation handling is the model's responsibility (see `tables` for a complete implementation):

- **Call `check_stop` before the first edit of a write.** If the flag is already set, no mutation is attempted and the transaction remains clean and committable.
- **Invalidate the transaction if a multi-edit write is stopped mid-way.** `engine::Tx` refuses to commit after a failed edit, but not after a failed read occurring between two edits.
- **Call `check_stop` during CPU-bound loops** that perform no tree reads (such as in-memory sorts).
- **Track model-allocated memory** and call `stop(StopReason::Memory)` if the operation exceeds its memory budget.

Commits themselves cannot be cancelled: `commit` clears the stop flag before running.

### A model, and the registry

Implement the `Model` trait to associate a type string (`KIND`) with a merge function factory (`merge_function::<S>()`). Register it with `model::register::<M>(&mut registry)` for any block store type. `model::registry()` returns a registry containing every built-in model: `named` and `tables` ([`tables.md`](tables.md), merge function `tables::Tables`).

The registry is part of the system configuration and must be populated before startup. Every restart of a system must register the same merge functions; any partition whose type is missing from the registry silently falls back to `HeadOnly`.

### A worked model: counters

In this example, each counter is a `u64` that clients can increment or decrement, subject to the invariant that a counter never drops below `0`. Two clients concurrently adding to the same counter should both succeed—something `named` cannot do, since both would replace the record and the second would conflict.

Instead, this model logs each operation as a relative delta and replays the operation log on `head` during merge. Its handle wraps `Partition::begin`, writes the log through `Edit` at commit time, and its merge function rejects any decrement that would underflow on `head`.

```rust
use std::fmt;
use std::io::Read;

use magoidb::btree::{BTree, BTreeError};
use magoidb::engine::{BlockStore, Edit, Error, Head, Partition, RecordKey, Snapshot, Tx};
use magoidb::model::{Entry, Log, Merge, Model, Replayed, Stop, replay};
use magoidb::partition::{Decision, MergeFunction, Proposal};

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

Registering `Counters` alongside the built-in models:

```rust
use magoidb::engine::{LocalConfig, Engine, TreeCaps};
use magoidb::model;

let mut config = LocalConfig { registry: model::registry(), ..LocalConfig::default() };
model::register::<Counters>(&mut config.registry);
let engine = Engine::local("data", config)?;
engine.create_partition("counters", KIND, TreeCaps::DEFAULT)?;
let db = engine.partition("counters")?;
```

Running two concurrent clients against the `counters` partition:

```rust
use magoidb::engine::CommitRejection;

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

Both of B's commits were built off the head, so the `Counters` merge function ran (an unregistered type would have returned `Stale` instead). Key takeaways from this model:

- **Write invariants once:** `apply` is generic over `Edit`. The client handle runs it against its local tree (immediately returning `false` if a decrement exceeds the counter), and `replay` runs it against the merged tree. Inside `merge`, `?` converts any `Error` returned by `apply` into a `Stop`.
- **Relative actions:** Because operations are relative deltas, B's `add(1, 5)` replays cleanly on top of A's `take(1, 60)`. Storing an absolute "set to 105" would have silently undone A's decrement.
- **Coverage without a write set:** Every key the handle modifies is either a counter (reconstructed by `replay`) or the log (persisted by `replay`). A model that also allows direct record edits would declare those keys using `changes` and merge them with `check` and `apply`, as `named` does.
- **Violation details:** A failed `Add` or `Take` encodes the counter's `u64` ID as the conflict detail. A malformed record produces `Error::Model(Refused::NotACounter)` on the client and a `Stop::Violation` with an empty detail during merge (verified by placing a malformed record on `head` and confirming the commit is rejected with an empty detail).
- **Log lifecycle:** `commit` flushes the log via `Log::finish` (which writes via `Edit::put` or removes the record if empty), and `replay` persists the proposal's log onto the merged entry.

### `named`, step by step

`named` wraps `Partition::begin` just like `Counters`, adding system-key protection (refusing direct edits to system keys) and the name catalog API. The name rules are written once as `CollatedStringSet` operations over `Edit`, invoked by the client on its transaction and by `replay` on the merged tree.

**Client `commit()` sequence:**

1. If no edits are pending, delegate straight to `engine::Tx::commit` (which sends nothing).
2. Call `log.finish(&mut tx)` to flush or clear the operation log.
3. Compute `model::changes(&tx)` and filter out `named`'s four system keys (`WRITE_SET`, `LOG`, `CATALOG`, and `STAMP`; the catalog is rebuilt by replaying the log).
4. Append `(key, Change::Replaced)` for every name deleted in the transaction.
5. Write the encoded write set to `named::WRITE_SET` and the base entry's index to `named::STAMP`.
6. Call `engine::Tx::commit`.

**Server `evaluate()` merge sequence:**

1. Read `named::STAMP` from the proposal. If it does not equal the proposal's base index, reject as a conflict with an empty detail (the commit was not created through the `named` handle).
2. Read and decode `named::WRITE_SET` from the proposal. If decoding fails, reject with an empty detail; if the write set names any system key, reject with that key as the detail.
3. If `base` equals `head`, return `Decision::Accept`.
4. Replay `named::LOG` onto the merged tree's catalog:
   - `Create`: reject if the name already exists, or if its key holds a record in `head` not resolved by record-level merging (i.e., neither removed by an earlier `Delete` in the same log nor declared in the write set with the record unchanged in `head`).
   - `Delete`: reject if the name is missing.
   - `Open`: reject if the name is missing; return `Replayed::Drop` so `Open` assertions are stripped from the stored log.
5. Call `merge.check(&changes)` to validate all record changes against `base`, `head`, and `proposal`.
6. Call `merge.apply(&changes, &steps)`, then persist the write set (taken from the proposal via `merge.take` if nothing was grafted, or re-encoded from `Landed::changes` if a record was grafted) and copy `named::STAMP` from the proposal via `merge.take`.
7. Return `Decision::Merge`.
