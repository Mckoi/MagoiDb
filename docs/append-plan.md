# Appends: implementation plan

This is a plan for making appends cheap and mergeable. Today an append is an ordinary
insert at the end of a record. Within one transaction that is already cheap. Across
commits it costs a read and a rewrite of the record's last leaf every time, and two
clients that append to the same record conflict. This plan adds an append that never
touches the leaves already there, and a merge rule that puts concurrent appends one
after the other.

It builds on the B-tree (`docs/btree-plan.md`), the partition service's `records` type
(`docs/partition-service-plan.md`, section 6) and the client API
(`docs/client-api-plan.md`).

Decisions that came from you are marked **(decided)**. Points you accepted when I
proposed them are marked **(agreed)**. Everything else is my choice, and the ones worth
your attention are listed in [Assumptions to confirm](#assumptions-to-confirm).

**Status:** proposed. Nothing is built.

Six things are easy to miss:

- **Leaving the base's leaves exactly as they were is what makes the merge cheap.**
  Then the merge function can tell an append from any other change, and can graft
  the new leaves, by reading branches only.
- **An appender doesn't know where its bytes will land.** If another client's append
  was committed first, it comes first. The offset is known only by reading the new
  head.
- **Only an explicit `append` is merged.** A write at a record's end made any other way
  is just as cheap, but it still conflicts. Code that creates a record, or reads one
  before it writes, relies on that conflict (section 6).
- **An in-doubt append must be resumed, never redone.** Redoing it would append the
  bytes twice. The client API's `transact` already follows this rule.
- **Every commit that appends adds at least one leaf.** Small appends committed one at
  a time leave many small leaves, so records need compacting from time to time
  (section 8).
- **The flush's tidying must not touch the base's entries.** Today it can merge a new
  leaf into the leaf before it, or turn a short hole next to new bytes into zeros.
  Either would change the base's leaves, so appended leaves are exempt from both.

## 1. Terms

| Term | Meaning |
| --- | --- |
| **Append** | Adding bytes at a record's end, through `BTree::append`. |
| **Base length** | `L`: the record's length in the base, where a transaction's appends begin. |
| **Suffix** | The entries of a record from offset `L` to its end. |
| **Pure append** | A change to a record that leaves its first `L` bytes stored as the same leaves and holes as in the base. |
| **Aligned** | An offset that falls between two bottom-level entries of the record, not inside a leaf. |

## 2. What an append costs today

- **Within a transaction it's cheap.** `choose` keeps an insert at a record's end in
  the record's own last entry. `insert_changes_leaf` and `insert_bottom` then add the
  bytes to the last leaf if it is not full, or if it is already a dirty buffer, up to
  twice the leaf cap. At flush, `tidy` joins neighbouring dirty buffers and cuts them
  into full leaves first. After the first append nothing more is read.
- **The first append in each transaction reads the last leaf.** If that leaf is stored
  and not full, the edit's load phase reads it (`load_leaf`), and the flush writes it
  again whole.
- **The bounds take more walks than they need.** `BTree::write` walks twice for the
  record's start and end (`edit_bounds`), reads the total length (`check_growth`), and
  then the splice walks again. Only the end is needed.
- **Each commit rewrites the tail and the right spine.** With the default caps
  (4,096-byte leaves, 102-entry branches), a commit that appends 100 bytes writes up to
  4 KiB of leaf again, plus one branch of about 4 KiB per level. The branches are what
  copy-on-write always costs. The leaf is not.
- **Concurrent appends conflict.** `Records` rejects a commit as a `Conflict` if any
  record it names differs between the base and the head, so two clients appending to
  one record from the same base can't both succeed.

## 3. Finding the end in one walk

`bytes_before(key, inclusive = true)` reaches the record's absolute end in one walk,
without the start.

The splice uses the start for one thing only: `insert_target` asks whether
`pos > record_start`, meaning "does the byte before the position belong to the record?",
so that new bytes join the record's own leaves. For an append, that question is "is the
record non-empty?", and the end walk can answer it. Either the entry just before the end
position has the record's key, or, when the end falls at the start of a child, so does
the parent's entry for the sibling before it.

So:

- **`Splice::record_start` becomes `joins_record: bool`.** Callers that know the start
  pass `pos > start`, and `append` passes whether the record is non-empty.
- **`locate::record_end_keeping`** returns the end and that flag, and keeps the branches
  it reads, as `record_bounds_keeping` does.
- **`BTree::append`** uses it. An append then costs one walk for the end, plus the
  splice's own walk. The two usually take the same path, so the splice reads nothing.
  When the record ends exactly where a child ends, they part: the end walk goes into
  the next child, to see whether the record carries on there, and the splice goes into
  the one before. Each then reads its own branches. `check_growth` reads the total
  from the root, which the end walk has loaded.

Addressing a splice as "the end of record k" instead of by position would make it one
descent in all. That is in section 12.

## 4. The new-leaf rule

```rust
/// Adds `bytes` at the end of record `key`, creating it if it is missing. The leaves
/// already stored for the record are left as they are.
pub fn append(&mut self, key: RecordKey, bytes: &[u8]) -> Result<(), BTreeError>;
```

- **If the record's last entry is a dirty leaf**, the bytes join it, as an insert does
  now. Joining costs no read, and a dirty last leaf was either made by an earlier append
  in this transaction, or changed by an ordinary edit, in which case the record is no
  longer a pure append anyway (section 6).
- **Otherwise** (a stored or clean leaf, or a hole), the bytes go beside it as new
  leaves. The last leaf is not read.
- **New leaves are marked `appended`**, a flag on the in-memory `Leaf` that lasts until
  the leaf is written. Large appends are applied in pieces, as `write` does.
- **The splice carries an append as its own kind of content**, `Insert::Append(bytes)`,
  so `insert_changes_leaf` and `insert_bottom` can tell it from an ordinary insert.

The flush's `tidy` leaves the base's entries alone next to appended leaves:

- **Step 2:** a short hole directly before an appended leaf stays a hole.
- **Step 4:** an appended leaf never merges into the untouched leaf before it.

Step 3 still joins appended leaves with the dirty leaves around them and cuts them full
first, so a transaction's appends become full leaves plus one partly filled last leaf.
Step 3 builds new leaves (`end_run`), so **the leaves it cuts from a run keep the
`appended` flag of the run's first leaf**. Without that, a single small append would
lose its flag in step 3, and step 4 would then merge it into the base's last leaf. A
run whose first leaf is appended starts at or after the base's end. A run whose first
leaf is not appended belongs to a record that is no longer a pure append.

Two other places build a dirty leaf from an old one, and both keep the flag too:

- `leaf_entries`, when `insert_bottom` cuts a buffer that has grown past twice the leaf
  cap;
- the partial flush, when a write fails and it puts the bytes not yet written back as
  a leaf.

**The service throughput plan changes the second of these.** Its step 4 rewrites the
partial flush's leaf writer to use `write_many`. Whichever plan is built second
carries the other's change: every leaf that a batch didn't write goes back with its
flag. If this plan is built first, the failed-partial-flush test in section 10 catches
a rewrite that drops it. (Throughput step 4 is built, so this plan is second. The
leaves a batch did not write are put back in `write_marked_leaves`
(`btree/pressure.rs`), where the unwritten pieces of one leaf next to each other go
back as one dirty leaf. That is where the flag must be carried.)

**A lost flag can't lose data.** The worst it does is let `tidy` change one of the
base's entries. The record is then not a pure append, and the merge answers a conflict
where it could have grafted (section 7).

The partial flush (`write_marked_leaves` in `pressure.rs`) writes dirty leaves as they
are, cut at the cap. It merges nothing and fills no hole, so it needs no exemption. It
can write an appended leaf early, and the next append in the same transaction then
finds a stored last leaf and starts another new leaf. That costs a little packing under
memory pressure, and changes nothing else.

## 5. Comparing and grafting by prefix

Two new tree operations. Both read branches only, never a leaf.

```rust
/// Whether the first `len` bytes of record `key` are stored as the same leaves and
/// holes in `a` and in `b`. Neighbouring holes count as one. A leaf that `len` falls
/// inside counts as the same only if it is the same block in both. False if the
/// record is shorter than `len` in either.
pub fn same_prefix_at(&self, a: Snapshot, b: Snapshot, key: RecordKey, len: u64)
    -> Result<bool, BTreeError>;

/// Puts the entries of record `key` in `from`, from `offset` to its end, after the end
/// of record `key` in the working tree. A hole that `offset` falls inside is cut.
/// Returns false, and changes nothing, if `offset` falls inside a leaf. An `offset`
/// at the record's end grafts nothing and returns true. One past it is `OutOfBounds`.
pub fn clone_suffix(&mut self, from: Snapshot, key: RecordKey, offset: u64)
    -> Result<bool, BTreeError>;
```

- `same_prefix_at` is `locate::same_record` with a length limit. It skips subtrees that
  are the same block in both versions, so it costs what the difference costs, not what
  the record costs.
- `clone_suffix` collects grafts as `locate::record_grafts` does, starting at `offset`,
  and inserts them with `Insert::Entries`, in runs, as `clone_record` does. Grafts
  always go beside the entries already there, so the record's existing leaves are not
  read.

## 6. The write set gains a kind

The `records` write set today is a sorted list of 16-byte keys. It becomes a sorted
list of 25-byte entries, little-endian:

```text
[key u128][kind u8][from u64]
kind 0: replaced    (from is 0)
kind 1: appended    (from is L, the base length)
kind 2: compacted   (from is C, section 8)
```

`encode_write_set`, `decode_write_set` and `write_write_set` take
`(RecordKey, Change)` pairs:

```rust
pub enum Change { Replaced, Appended { from: u64 }, Compacted { upto: u64 } }
```

A list that does not decode (not whole entries, keys not rising, an unknown kind, or a
`from` other than 0 for kind 0) is a conflict with no detail, as now.

**The transaction decides the kind** (`docs/client-api-plan.md`, section 6):

- the first change to a key that is an explicit append makes it `Appended { from }`,
  with `from` the record's length at that moment, which is still the base length;
- further explicit appends keep it;
- `Tx::compact` as the first change to a key makes it `Compacted` (section 8);
- any other change, before or after, makes it `Replaced` for the rest of the
  transaction. That includes an append to a compacted record, and a compaction of an
  appended one. **(agreed)**

**Cost and kind are separate.** Every edit that only adds bytes at a record's end goes
through `BTree::append`, so it reads no leaf:

- `Tx::append(key, bytes)` and `RecordMut::append(bytes)`, which this plan adds to the
  client API;
- a `RecordMut` write run that starts at the record's length, so
  `seek(SeekFrom::End(0))` followed by `write_all` reads no leaf;
- `Tx::insert` at the record's length.

**Only the explicit appends, the first two, are declared `Appended`.** **(agreed)**
The others are `Replaced`, and conflict as they do today. A merged append lands after
whatever was committed first, and that is right only for code that asked for it:

- Two clients that each create record `k` by writing at offset 0 would otherwise both
  succeed, and the record would hold one's bytes followed by the other's. Today the
  second is a conflict.
- Code that reads the record, or takes `stream_position`, and then writes at the end
  has used a length that a merge would change.

An explicit append says the caller doesn't depend on where the bytes land. A `Replaced`
record whose edits were all appends still merges when the head didn't change it, like
any other record.

Two edits near the end are not appends:

- A write run that starts before the end and runs past it overwrites, and the record
  becomes `Replaced`.
- A write after a seek past the end first opens a hole with `shift`, so the record
  becomes `Replaced`. Appending a hole is in section 12.

## 7. The merge rule

`Records::evaluate` becomes:

```text
decode the write set; a system key is a conflict, as now
if the base is the head: accept

check every entry, before changing anything:
    Replaced:
        same_record_at(base, head, k), else conflict on k
    Appended { from: L }:
        if same_record_at(base, head, k):                   take the proposal's record
        else if record_len_at(base, k) == L
            and same_prefix_at(base, proposal, k, L)
            and same_prefix_at(base, head, k, L):           graft the proposal's suffix
        else:                                               conflict on k

apply:
    clone_record(proposal, k)        for each record taken whole
    clone_suffix(proposal, k, L)     for each suffix; false is a conflict on k
    the write set:
        if no suffix was grafted:    clone_record(proposal, WRITE_SET)
        else:                        write it again, with each grafted entry's
                                     `from` set to the record's length in the head
merge
```

- **The pure-append check** (`same_prefix_at(base, proposal, k, L)`) makes sure the
  proposal changed nothing before `L`. Without it, a client that declared an append but
  also edited earlier bytes would have those edits dropped without anyone noticing.
  It is made only when a suffix is grafted. A record the head didn't change is taken
  whole from the proposal, so nothing the client did to it can be dropped.
- **The result for a record both sides appended to** is the base, then what the head
  appended, then what the proposal appended. Appends land in commit order, and each
  commit's bytes stay together.
- **The merged write set says where the bytes landed.** **(agreed)** The proposal's
  `from` is the base length, which is no longer where its bytes begin. So for each
  grafted suffix
  the merge sets `from` to the record's length in the head, and writes that list with
  `write_write_set`. Then every entry's write set still describes the difference from
  the entry before it, which the partition plan's model test checks. An appender can
  also find its bytes by reading the write set of the entry it committed.
- **The suffix is always aligned once the pure-append check passes.** The proposal's
  first `L` bytes are then the base's whole record, as the same entries, so `L` is an
  entry boundary, or falls inside a hole, which `clone_suffix` cuts. A `false` from
  `clone_suffix` here would mean a broken tree. The merge answers it as a conflict on
  `k`, not as an error. **(agreed)** The worker turns an error into `Unavailable`,
  which the client sends again until `commit_timeout`, and this failure would be the
  same every time.
- **Only explicit appends are merged.** A write at a record's end made some other way
  is `Replaced` (section 6), and is a conflict if the head changed the record.
- **A function that fails partway, or rejects after it began to apply,** leaves a
  half-merged tree, which the worker throws away (`BTree::discard`) after every job.
- **The cost** is branch reads only, as for the rule today, plus one leaf write for
  the write set when a suffix was grafted.

## 8. Fragmentation and compaction

Each commit that appends to a record adds at least one leaf. A record built from many
small commits has many small leaves: reading it touches more blocks, and its
bottom-level branches hold more entries.

**`Tx::compact(key)`** calls a new `BTree::compact(key)`, which writes the record again
as full leaves, with the same bytes.

- **It starts at the first leaf that is below the leaf cap and has another leaf
  straight after it.** **(agreed)** It finds that leaf from the entry sizes in the
  branches. The full leaves before it are left as they are, so compacting a log a
  second time costs its fragmented tail, not the whole record.
- **Holes stay holes.** **(agreed)** From the starting leaf to the record's end, each run of leaves
  between holes is read and written again on its own. The one exception is the
  flush's own rule: a short hole next to a rewritten leaf becomes zeros, as today.
- **A record with no such leaf is left alone**, and is not added to the write set.

The write set marks the record `Compacted { upto: C }`, where `C` is the base length.
The merge rule gains a case:

```text
Compacted { upto: C }:
    if same_record_at(base, head, k):               take the proposal's record
    else if record_len_at(base, k) == C
        and record_len_at(proposal, k) == C
        and same_prefix_at(base, head, k, C):       clone_record(proposal, k),
                                                    then clone_suffix(head, k, C);
                                                    false is a conflict on k
    else:                                           conflict on k
```

- **A compaction merges with appends committed while it ran.** The compacted bytes
  come first, then the head's appends.
- **The two length checks make the head's suffix aligned.** With `C` the base length,
  the head's first `C` bytes are the base's whole record as the same entries, for the
  same reason as in section 7. Without the check, a wrong `C` would repeat bytes or
  cut a leaf.
- **The merge trusts that the bytes are the same.** It can't check that without
  reading every leaf, so it trusts the declaration, as the partition plan trusts
  declared changes (its assumption 13).
- **An append built on a base from before a committed compaction is a conflict.** The
  head no longer has the base's leaves. The appender starts again from the new head,
  which `transact` does.

Compaction is explicit for now. Doing it automatically, for example when a record has
more appended leaves than some count, is in section 12.

## 9. Files

| File | Change |
| --- | --- |
| `src/btree.rs` | `append`, `same_prefix_at`, `clone_suffix`, `compact` |
| `src/btree/locate.rs` | `record_end_keeping`, the prefix compare, grafts from an offset, finding where a compaction starts |
| `src/btree/edit.rs` | `joins_record` in place of `record_start`; `Insert::Append` and the new-leaf rule in `insert_bottom` and `insert_changes_leaf`; `leaf_entries` keeps the `appended` flag |
| `src/btree/node.rs` | the `appended` flag on `Leaf` |
| `src/btree/flush.rs` | `tidy` steps 2 and 4 leave the base's entries alone; step 3 keeps the flag |
| `src/btree/pressure.rs` | a leaf put back after a failed write keeps the flag, also once the throughput plan's `write_many` is there |
| `src/partition/merge.rs` | `Change`, the new write-set encoding, the merge rule |
| `src/magoi/` | `Tx::append`, `RecordMut::append`, `Tx::compact`, choosing each key's kind |

## 10. Tests

- **B-tree** (`btree/tests/graft.rs`, the model test):
  - `append` on a record whose last leaf is stored and not full reads no leaf, which
    `TestStore` counts;
  - after a flush, `same_prefix_at(base, new, k, L)` holds for every appended record;
  - `tidy` neither merges an appended leaf into the leaf before it nor fills a hole
    before it;
  - the flag survives: two appends to a record that ends in a short hole, the second
    growing the first's dirty leaf past twice the leaf cap, leave the hole, and so
    does an appended leaf that a failed partial flush put back;
  - `same_prefix_at` on shared subtrees, on a length inside a leaf, inside a hole, at
    0, at the record's length and past it;
  - `clone_suffix` at an aligned offset, inside a hole, inside a leaf (returns
    false, nothing changed), at the record's end and past it;
  - `compact` leaves the leading full leaves and the holes as they are, reads only the
    leaves it writes again, and changes nothing in a record that is already compact;
  - the model test appends and compacts at random alongside its other edits, and
    checks the rule above at every flush.
- **Merge** (`partition_tests.rs`, on a `SimCluster`):
  - two clients append to one record from the same base. Both are committed, in commit
    order, and the second entry's write set gives the offset where its bytes landed;
  - an append against a head that replaced or truncated the record is a conflict;
  - a declared append that also changed earlier bytes is a conflict when the head
    changed the record, and is taken whole when it didn't;
  - two clients both creating a record by appending;
  - a `Replaced` record whose only change added bytes at the end is a conflict when
    the head changed the record;
  - a compaction that merges with an append committed meanwhile;
  - an append built on a base from before a committed compaction is a conflict;
  - a compaction with a wrong `upto`, or one that changed the record's length, is a
    conflict;
  - a write set in the old 16-byte format is a conflict with no detail.
- **Client API:** a write at the end through `Write`, and `Tx::insert` at the record's
  length, read no leaf and are `Replaced`. Two transactions that each create the same
  record that way conflict. An append and a compaction of one record in one
  transaction make it `Replaced`.
- **Partition model test:** some clients append and some replace, and the model
  expects the concatenation in commit order. Each entry's write set still matches the
  difference from the entry before it.

## 11. Build order

Each step ends with `cargo test`, `cargo clippy --all-targets -- -D warnings` and
`cargo fmt --check` passing.

1. **Prefix compare and suffix grafts.** `same_prefix_at` and `clone_suffix`, with
   their tests.
2. **`BTree::append`.** The end walk, `joins_record`, `Insert::Append`, the new-leaf
   rule, the flag and the tidy exemptions.
3. **The merge rule.** `Change`, the new encoding and `Records::evaluate`, tested with
   trees built by hand.
4. **The client API.** `Tx::append`, `RecordMut::append`, end-writes through
   `BTree::append` and the choice of kind. This needs the client API plan's steps 2
   and 3.
5. **Compaction.** `BTree::compact`, `Tx::compact` and its merge case.
6. **Tidy-up.** Update the Architecture section of `CLAUDE.md`, and the partition plan's
   description of the `records` write set.

## 12. Later

- **A splice addressed by record end**, so an append is one descent in all.
- **Telling an appender where its bytes landed**, in the commit's reply. Until then it
  can read the write set of the entry it committed (section 7).
- **Appending a hole**, so a write after a seek past the end can be a declared append.
- **Compacting automatically**, once records can report how many leaves they have.
- **Packing the right edge full** for records written in key order. Settling spreads a
  branch's entries evenly between `MIN` and `MAX`, so a tree that only grows at its
  right edge leaves its branches partly filled.
- **Merging inserts in the middle of a record**, which needs the partition plan's
  `clone_range` and its awkward cases at both ends of the range.

## Assumptions to confirm

1. **Extend `records` with kinds, changing its write-set encoding**, rather than adding
   a separate type for appendable records. Nothing stored needs migrating.
2. **An append joins a dirty last leaf, and starts new leaves only after a stored or
   clean one.** Joining is free, and a dirty last leaf means the transaction already
   created it or the record is no longer a pure append.
3. **Only the explicit `append` calls are declared `Appended`** (section 6). `Write` at
   the end and `Tx::insert` at the record's length are as cheap, but stay `Replaced`,
   so creating a record twice, or reading before writing, still conflicts. The other
   choice is to merge every edit that only adds at a record's end.
4. **The merge checks that each grafted append is pure**, at the cost of a branch walk
   per grafted record, rather than trusting the declaration.
5. **Compaction is a write-set kind that the merge trusts** for the bytes, checking
   only the lengths, and is explicit only.
6. **`BTree::append`, `same_prefix_at`, `clone_suffix` and `compact` are public** on
   `BTree`, like `clone_record` and `same_record_at`.
7. **The merge writes the write set again when it grafts a suffix** (section 7), so
   `from` is where the bytes landed. That costs one leaf write per such merge. The
   other choice is to clone the proposal's write set as it is, and change what the
   partition plan's model test expects.
8. **A compaction starts at the first leaf below the cap, keeps holes, and makes an
   append in the same transaction `Replaced`** (sections 6 and 8).
9. **A merge that finds a suffix not aligned answers a conflict**, not an error, so the
   client is not left sending the commit again.

Your answers:

- **3, 7, 8 and 9:** accepted. These four were my choices in the fixes that followed
  the review of 18 November 2026, and are marked **(agreed)** where the plan states
  them.
- **1, 2, 4, 5 and 6** are still open.
