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

**Status:** agreed. Reviewed against the code on 18 November 2026, the review's fixes
folded in on 19 November 2026 (see
[Review against the code](#review-against-the-code-18-november-2026)), and every
assumption answered on 19 November 2026. Built, steps 1 to 6, on 19 November 2026;
the [Implementation notes](#implementation-notes) say how, and where the code departs
from the sections above. Committed as `677e2a2`.

Six things are easy to miss:

- **Leaving the base's leaves exactly as they were is what makes the merge cheap.**
  Then the merge function can tell an append from any other change, and can graft
  the new leaves, by reading branches only.
- **An appender doesn't know where its bytes will land.** If another client's append
  was committed first, it comes first. The offset is known only by reading the new
  head.
- **Only an explicit `append` is merged.** A write at a record's end made any other way
  takes today's path, joining the record's last leaf, and still conflicts. Code that
  creates a record, or reads one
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
record non-empty?", and the end walk can answer it: whether the byte just before the end
position belongs to the record. The walk carries the answer down as a flag, as
`record_pieces` does with `before_is_key`. At each level, going into an entry other
than the first sets it to whether the entry before has the record's key; going into the
first leaves it as the level above set it. A missing record, or one past every key,
gives false. When the end falls at the start of a child that is itself a first child,
the deciding entry is higher up, perhaps in the root, which is why the flag is carried
rather than read from the parent alone.

So:

- **`Splice::record_start` becomes `joins_record: bool`.** Callers that know the start
  pass `pos > start`, and `append` passes whether the record is non-empty: for an
  append applied in pieces, true for every piece after the first. A wrong flag does not
  misplace bytes, since `choose` decides where they go, but it sends the load phase down
  a path the splice does not take, and the splice panics on a child it did not load.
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
  longer a pure append anyway (section 6). **(agreed)**
- **Otherwise** (a stored or clean leaf, or a hole), the bytes go beside it as new
  leaves. The last leaf is not read. **(agreed)**
- **New leaves are marked `appended`**, a flag on the in-memory `Leaf` that lasts until
  the leaf is written. The write phase keeps a written `Leaf` in memory, so it clears
  the flag there. Large appends are applied in pieces, as `write` does.
- **Only declared appends use this rule** (section 6). Every other write at a record's
  end is an ordinary insert, which joins the last leaf as today.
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
- the partial flush, when a batch fails and it puts the bytes not yet written back as
  a leaf. It gathers the marked leaves' pieces in `marked_pieces` and writes them in
  one `write_many` in `write_leaves` (`btree/pressure.rs`); `write_marked_leaves` then
  puts back the pieces the batch did not write, those of one leaf next to each other
  as one dirty leaf, which takes the flag of the leaf it came from. The
  failed-partial-flush test in section 10 covers it.

The other places that build a leaf from an old one drop the flag, and need not keep
it: a hole opened inside a leaf, and the leaves that tidy steps 2 and 4 build, come only
after an edit that is not an append, or from a merge that appended leaves are exempt
from. Everything that moves entries rather than rebuilding them keeps the flag with its
leaf: settling, spreading, splitting, restoring the pools after a failed flush, and the
partial flush's branch parts.

**A lost flag can't lose data.** The worst it does is let `tidy` change one of the
base's entries. The record is then not a pure append, and the merge answers a conflict
where it could have grafted (section 7).

The partial flush writes dirty leaves as they are, cut at the cap. It merges no leaf
and fills no hole, so it needs no exemption. It does join neighbouring holes when it
pools bottom branches, which is harmless, since neighbouring holes count as one. It
can write an appended leaf early, and the next append in the same transaction then
finds a stored last leaf and starts another new leaf. That costs a little packing under
memory pressure, and changes nothing else.

## 5. Comparing and grafting by prefix

Two new tree operations. Both read branches only, never a leaf.

```rust
/// Whether the first `len` bytes of record `key` are stored as the same leaves and
/// holes in `a` and in `b`. Neighbouring holes count as one, and a hole that `len`
/// falls inside counts up to `len` in each. A leaf that `len` falls inside counts as
/// the same only if it is the same block in both. False if the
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
  the record costs, and it stops collecting at `len`, so it reads no branch past it.
  Its shortcut for two equal roots must still check that the record is at least `len`
  long. Counting a hole only up to `len` makes `[hole 10]` and `[hole 5, leaf]` agree
  for `len <= 5`, which section 7's alignment argument needs.
- `clone_suffix` collects grafts as `locate::record_grafts` does, but skips children by
  size down to `offset`, as `read_range` does, so it reads only the branches over the
  suffix (`record_grafts` goes into every child from the record's start). It inserts
  them with `Insert::Entries`, in runs, as `clone_record` does. Grafts
  always go beside the entries already there, so the record's existing leaves are not
  read.

## 6. The write set gains a kind

The `records` write set today is a sorted list of 16-byte keys. It becomes a sorted
list of 25-byte entries, little-endian. The `records` type is extended this way, rather
than a separate type added for appendable records; nothing stored needs migrating.
**(agreed)**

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

**The transaction decides the kind** (`docs/client-api-plan.md`, section 6) when it
notes the key, which is before the edit runs. So an edit that fails still counts as a
change, as it already counts in the write set. An edit of no bytes (an empty insert or
append, a delete of 0, removing a missing record) is not a change, and notes nothing,
through `Tx` or a handle alike:

- the first change to a key that is an explicit append makes it `Appended { from }`,
  with `from` the base length. `BTree::append` walks to the end only, so the
  transaction reads `from` once at commit, with `record_len_at` on the base;
- further explicit appends keep it;
- `Tx::compact` as the first change to a key makes it `Compacted` (section 8);
- any other change, before or after, makes it `Replaced` for the rest of the
  transaction. That includes an append to a compacted record, and a compaction of an
  appended one. **(agreed)**

**The explicit appends** are the calls this plan adds to the client API. Only they go
through `BTree::append`, so they read no leaf:

- `Tx::append(key, bytes)`;
- `RecordMut::append(bytes)`. It applies a gathered write run first, so a `Write` at
  the end followed by `append` makes the key `Replaced`. Then it gathers its own bytes
  in an append run, up to `write_buffer`, applied as one `BTree::append`, and leaves the
  position at the record's end, with `len` counting the gathered bytes. Any other
  operation applies the append run first, as for a write run. **(agreed)**
- `Tx::appender(key)`, a handle whose `Write` makes explicit appends, gathered the same
  way, so that `io::copy` and `BufWriter` can append. `Write` on a `RecordMut` cannot,
  since it overwrites. **(agreed)**

**Only the explicit appends are declared `Appended`.** **(agreed)** Every other write
at a record's end (a `RecordMut` write run that starts at the record's length,
`RecordMut::insert` there, and `Tx::insert` at the record's length) is `Replaced`, and
conflicts as it does today. It also takes today's path: it joins the record's last
leaf, reading it once in a commit if it is stored and not full, so that ordinary
records do not gain a leaf with every commit. **(agreed)** A merged append lands after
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
                                     `from` set to record_len_at(head, k), read in
                                     the check phase
merge
```

- **The pure-append check** (`same_prefix_at(base, proposal, k, L)`) makes sure the
  proposal changed nothing before `L`. Without it, a client that declared an append but
  also edited earlier bytes would have those edits dropped without anyone noticing.
  It is made only when a suffix is grafted. A record the head didn't change is taken
  whole from the proposal, so nothing the client did to it can be dropped. The check
  costs a branch walk per grafted record, rather than trusting the declaration.
  **(agreed)**
- **The result for a record both sides appended to** is the base, then what the head
  appended, then what the proposal appended. Appends land in commit order, and each
  commit's bytes stay together.
- **The merged write set says where the bytes landed.** **(agreed)** The proposal's
  `from` is the base length, which is no longer where its bytes begin. So for each
  grafted suffix the merge sets `from` to the record's length in the head snapshot
  (`record_len_at(head, k)`, read in the check phase, since the working tree's length
  by then includes the suffix), and writes that list with `write_write_set`. A suffix
  grafted by a compaction (section 8) also makes it write the list again, with the
  `Compacted` entries' `upto` as they were. Then every entry's write set describes the
  difference from the entry before it. The partition model test checks today that an
  entry's write set is exactly the client's declaration, so its expectation changes:
  for each `Appended` key, `from` is the record's length in the model before the entry.
  A proposal taken whole keeps its write set, so a client outside the client API that
  declares an impure `Appended` misstates its change there: the merge trusts `from`.
  An appender can also find its bytes by reading the write set of the entry it
  committed.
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
- **The cost** is branch reads and the one leaf read of the proposal's write set, as
  for the rule today, plus one leaf write for the write set when a suffix was grafted.

## 8. Fragmentation and compaction

Each commit that appends to a record adds at least one leaf. A record built from many
small commits has many small leaves: reading it touches more blocks, and its
bottom-level branches hold more entries.

**`Tx::compact(key)`** calls a new `BTree::compact(key)`, which writes the record again
as full leaves, with the same bytes.

- **It starts at the first leaf that is below the leaf cap and has another leaf
  straight after it.** **(agreed)** As built, and agreed after the build, it starts
  back from there over the short leaves, short holes and dirty leaves just before it,
  to the last clean full leaf or long hole, which the rewrite would otherwise pull in
  (Implementation notes, step 5). It finds that leaf from the entry sizes in the
  branches, which hold no summary, so it reads every bottom branch of the record up to
  that leaf. The full leaves before it are left as they are, so compacting a log a
  second time reads and writes only its fragmented tail's leaves, though it still reads
  the whole record's branches.
- **It packs the leaves itself.** **(agreed)** From the starting leaf to the record's
  end, each run of leaves between holes is removed, and its bytes are inserted again in
  pieces, packed into full leaves as `write` does. As built, and agreed after the
  build, each piece is one `replace` of the same length, so a failure loses no bytes.
  The flush cannot be left to do it:
  tidy joins and cuts dirty leaves only within one pool of bottom branches, so leaves at
  a boundary between pools could stay short and a second compaction would not be a
  no-op; and `replace` is one splice, too large for a long run.
- **Holes of at least `small_hole_cutoff` stay holes.** **(agreed)** A shorter hole next
  to a rewritten run becomes zeros, by the flush's own rule (tidy step 2), as for any
  edit. As built, and agreed after the build, `compact` writes those zeros itself, so
  that the flush's pools cannot change the outcome. It also enters a long hole whose
  pieces lie in different bottom branches again as one entry: that keeps this rule
  (the flush would otherwise see each piece below the cutoff and fill it), and changes
  nothing agreed. With the default cutoff, the leaf cap, that is every hole under 4 KiB beside a
  run.
- **A record with no such leaf is left alone**, and is not added to the write set:
  `Tx::compact` notes the key only once `BTree::compact` reports a change, unlike the
  other edits. That is safe because a compaction leaves the bytes as they were.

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
  declared changes (its assumption 13), and checks only the lengths. **(agreed)**
- **An append built on a base from before a committed compaction is a conflict.** The
  head no longer has the base's leaves. The appender starts again from the new head,
  which `transact` does.

Compaction is explicit for now. **(agreed)** Doing it automatically, for example when a record has
more appended leaves than some count, is in section 12.

## 9. Files

| File | Change |
| --- | --- |
| `src/btree.rs` | `append`, `same_prefix_at`, `clone_suffix`, `compact`, all public, like `clone_record` and `same_record_at` **(agreed)** |
| `src/btree/locate.rs` | `record_end_keeping`, the prefix compare, grafts from an offset, finding where a compaction starts |
| `src/btree/edit.rs` | `joins_record` in place of `record_start`; `Insert::Append` and the new-leaf rule in `insert_bottom` and `insert_changes_leaf`; `leaf_entries` keeps the `appended` flag |
| `src/btree/node.rs` | the `appended` flag on `Leaf` |
| `src/btree/flush.rs` | `tidy` steps 2 and 4 leave the base's entries alone; step 3 keeps the flag; the write phase clears it |
| `src/btree/pressure.rs` | a leaf that `write_marked_leaves` puts back after a failed batch keeps the flag |
| `src/partition/merge.rs` | `Change`, the new write-set encoding, the merge rule |
| `src/main.rs`, `src/partition_tests.rs`, `src/partition_tests/model.rs` | the callers of the write-set functions move to `(key, Change)` pairs; the model test's new write-set expectation (section 7) |
| `src/magoi/` | `Tx::append`, `RecordMut::append`, `Tx::appender`, `Tx::compact`, choosing each key's kind, no noting for edits of no bytes; in step 3, `Tx` writing every key as `Replaced` |

## 10. Tests

- **B-tree** (`btree/tests/graft.rs`, the model test):
  - `append` on a record whose last leaf is stored and not full reads no leaf, which
    `TestStore` counts;
  - after a flush, `same_prefix_at(base, new, k, L)` holds for every appended record;
  - `tidy` neither merges an appended leaf into the leaf before it nor fills a hole
    before it;
  - the flag survives: two appends to a record that ends in a short hole, the second
    growing the first's dirty leaf past twice the leaf cap, leave the hole, and so
    does an appended leaf that a failed partial flush put back; and the flag is cleared
    once its leaf is written;
  - `joins_record` for an end at a child boundary two levels deep, and for a missing
    record at a boundary;
  - `same_prefix_at` on shared subtrees, on a length inside a leaf, inside a hole, at
    0, at the record's length and past it, reading no branch past `len`;
  - `clone_suffix` at an aligned offset, inside a hole, inside a leaf (returns
    false, nothing changed), at the record's end and past it, reading only the
    branches over the suffix;
  - `compact` leaves the leading full leaves and the holes of at least
    `small_hole_cutoff` as they are, reads only the leaves it writes again, packs
    leaves across a boundary between bottom branches, and changes nothing in a record
    that is already compact;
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
  - a compaction that merges with an append committed meanwhile, whose merged write
    set keeps the compaction's `upto`;
  - an append built on a base from before a committed compaction is a conflict;
  - a compaction with a wrong `upto`, or one that changed the record's length, is a
    conflict;
  - a write set in the old 16-byte format is a conflict with no detail.
- **Client API:**
  - a write at the end through `Write`, `RecordMut::insert` there and `Tx::insert` at
    the record's length are `Replaced` and join the last leaf rather than adding one,
    and two transactions that each create the same record that way conflict;
  - `Tx::append`, `RecordMut::append` and `Tx::appender` (through `io::copy`) are
    `Appended` and read no leaf;
  - a gathered write run followed by `RecordMut::append` makes the key `Replaced`, and
    so does `Write` after an append;
  - an edit of no bytes notes nothing, and a failed one counts as a change; the
    write-set test checks each key's kind;
  - an append and a compaction of one record in one transaction make it `Replaced`,
    and a compaction that changes nothing notes nothing.
- **Partition model test:** some clients append and some replace, and the model
  expects the concatenation in commit order. Its write-set check changes (section 7):
  each entry's write set names the keys the entry changed, and for each `Appended` key
  `from` is the record's length in the model before the entry.

## 11. Build order

Each step ends with `cargo test`, `cargo clippy --all-targets -- -D warnings` and
`cargo fmt --check` passing.

1. **Prefix compare and suffix grafts.** `same_prefix_at` and `clone_suffix`, with
   their tests.
2. **`BTree::append`.** The end walk, `joins_record`, `Insert::Append`, the new-leaf
   rule, the flag and the tidy exemptions.
3. **The merge rule.** `Change`, the new encoding and `Records::evaluate`, tested with
   trees built by hand. Every caller of the write-set functions moves to
   `(key, Change)` pairs in this step (`magoi/tx.rs`, writing every key as `Replaced`
   until step 4, `magoi/tests.rs`, `main.rs`, `partition_tests.rs` and
   `partition_tests/model.rs`, with the model test's new expectation), so that the
   step's checks pass.
4. **The client API.** `Tx::append`, `RecordMut::append`, `Tx::appender`, the choice
   of kind, and no noting for edits of no bytes. The client API plan's steps 2 and 3,
   which this needs, are built.
5. **Compaction.** `BTree::compact`, `Tx::compact` and its merge case.
6. **Tidy-up.** Update the Architecture section of `CLAUDE.md`, the partition plan's
   description of the `records` write set, and the client API plan's description of
   writes at a record's end (its section 7 and Implementation notes).
   `record_end_keeping` should follow whatever the client API plan's step 5 does to
   `record_bounds_keeping`.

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
   the end and `Tx::insert` at the record's length stay `Replaced`, and keep today's
   path, joining the last leaf, so creating a record twice, or reading before writing,
   still conflicts. The other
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
8. **A compaction starts at the first leaf below the cap, keeps holes of at least
   `small_hole_cutoff`, and makes an append in the same transaction `Replaced`**
   (sections 6 and 8).
9. **A merge that finds a suffix not aligned answers a conflict**, not an error, so the
   client is not left sending the commit again.

Your answers:

- **3, 7, 8 and 9:** accepted. These four were my choices in the fixes that followed
  the review of 18 November 2026, and are marked **(agreed)** where the plan states
  them.
- **The review against the code** (its section at the end): on 19 November 2026 the
  user accepted every item. For the three choices: only declared appends take the
  new-leaf path, and other end-writes keep today's (finding 3); `RecordMut::append`
  gathers its bytes, and `Tx::appender` is added (finding 4); `compact` packs leaves
  itself, and holes of at least `small_hole_cutoff` stay holes (finding 5). All are
  folded into the sections above and marked **(agreed)** there. Assumptions 3 and 8
  now read accordingly.
- **1, 2, 4, 5 and 6:** accepted as written, on 19 November 2026, and marked
  **(agreed)** where the plan states them.
- **After the build** (19 November 2026): the user accepted the three readings of
  section 8 that `compact` takes, listed in the Implementation notes: it writes short
  holes beside the rewrite as zeros itself; it starts back from the first fragment
  over the short leaves, short holes and dirty leaves just before it, to the last
  clean full leaf or long hole; and it rewrites in same-length pieces rather than
  removing runs and inserting them again. Section 8's points are agreed as built.

## Review against the code (18 November 2026)

The plan was read against the code as it is after the service throughput plan's step 4
and the client API plan's steps 1 to 4 (commit `2fa7d76`), by two agents, one for the
tree and one for the merge and the client API, and their findings were checked against
the code. On 19 November 2026 the user accepted every item, choosing the proposed answer
for each of the three choices, and all are folded into the sections above. This list
is kept as the record of the review.

**The plan cannot be built as written:**

1. **Step 3 breaks the build.** Six places call the write-set functions with today's
   signatures: `magoi/tx.rs`, `magoi/tests.rs`, the load tool (`main.rs`),
   `partition_tests.rs` (three) and `partition_tests/model.rs` (two). Step 3 must move
   them to `(key, Change::Replaced)` pairs, with `Tx` writing every key as `Replaced`
   until step 4, and section 9 must list those files.
2. **The partition model test's expectation must change.** It checks that an entry's
   write set is byte for byte the client's own declaration (`model.rs:264-265`), and a
   merge that grafts rewrites `from`. Section 7 says that test already checks the
   difference from the entry before; it does not. The new expectation: for each
   `Appended` key, `from` is the record's length in the model before the entry.

**Choices:**

3. *Choice.* **Ordinary end-writes through `BTree::append` fragment records.** Section 6
   sends every edit that only adds at the end through `BTree::append`. With the new-leaf
   rule and the tidy exemptions, each commit that writes a little at the end through
   `Write` or `Tx::insert` then adds a leaf that is never merged back, yet such records
   are `Replaced` and never graft. Proposed: only declared appends use the new-leaf
   rule; other end-writes keep today's path, which reads the last leaf once a commit
   and joins it.
4. *Choice.* **`RecordMut::append` is not specified.** Proposed: it applies a gathered
   write run first (so a `Write` at the end followed by `append` makes the key
   `Replaced`), gathers its own bytes in an append run applied as one `BTree::append`,
   and leaves the position at the end, with `len` counting the gathered bytes. And,
   since `io::copy` and `BufWriter` can only produce `Replaced` changes through
   `Write`, a `Tx::appender(key)` handle whose `Write` makes declared appends.
5. *Choice.* **`compact` cannot rely on the flush to repack, nor keep short holes.**
   Tidy joins and cuts dirty leaves only within one pool of bottom branches, so leaves
   at a level-1 boundary can stay short and a second `compact` would not be a no-op;
   and `replace` is one splice, so a long run cannot be rewritten in one. Tidy step 2
   also turns any hole below `small_hole_cutoff` (by default the leaf cap) next to a
   rewritten leaf into zeros. Proposed: `compact` removes each run and inserts its
   bytes in pieces, packed into full leaves as `write` does; holes of at least
   `small_hole_cutoff` stay holes, and shorter ones next to a rewritten run become
   zeros as the flush does today.

**Corrections:**

6. **When the kind is decided.** The client API notes a key before its edit runs, even
   if the edit fails. The kind must be decided at the same point, so a failed edit
   counts as a change; otherwise a partial `write` in pieces could come before an
   `Appended` whose `from` is not the base length. `Tx` also notes edits of no bytes
   (`insert` of nothing, `delete` of 0, `remove` of a missing record) where `RecordMut`
   does not: neither should, so that an empty edit does not turn an append `Replaced`.
7. **Where `from` comes from.** `BTree::append` walks to the end only and never learns
   the length. `from` is the base length by definition (an `Appended` key has no other
   change), so the transaction reads it once at commit, with `record_len_at` on the
   base, and section 3's cost stands.
8. **`clone_suffix` and `same_prefix_at` cost.** `record_grafts` goes into every child
   from the record's start, so it reads all the record's branches. `clone_suffix` must
   skip children by size down to `offset`, as `read_range` does, and `same_prefix_at`
   must stop at `len`. Otherwise each grafted append costs the whole record's branches.
9. **`same_prefix_at`'s definition.** A hole that `len` falls inside counts up to `len`
   in each version, so `[hole 10]` and `[hole 5, leaf]` agree for `len <= 5`, which
   section 7's alignment argument needs. The shortcut for equal roots must still check
   the length, for the "false if shorter" rule.
10. **`joins_record`.** "The parent's entry for the sibling before it" is wrong when the
    child is itself a first child: the deciding entry is at the lowest level where the
    walk did not take the first entry, perhaps the root. Carry a flag down the walk, as
    `record_pieces` does. A wrong flag makes the splice step into a child it did not
    load and panic. Tests: an end at a child boundary two levels deep, and a missing
    record at a boundary.
11. **The `appended` flag.** The write phase keeps a written `Leaf` in memory
    (`flush.rs`), so the flag must be cleared there, as "lasts until the leaf is
    written" means. The leaves rebuilt by `end_run`, `leaf_entries` and the partial
    flush's put-back drop it, as section 4 says; the others that rebuild a leaf (a hole
    opened inside a leaf, tidy steps 2 and 4) only follow an edit that is not an append
    or a merge that appended leaves are exempt from, and section 4 should say so.
    Everything that moves entries (settling, spreading, splitting, restoring after a
    failed flush, the partial flush's branch parts) keeps it.
12. **The merge's rewrite of the write set.** `from` is the record's length in the head
    snapshot (`record_len_at(head, k)`, read in the check phase), not in the working
    tree, which by then holds the suffix. The write set is written again whenever any
    suffix is grafted, by an append or a compaction, and `Compacted` entries keep their
    `upto`. A proposal built outside the client API that declares an impure `Appended`
    and is taken whole keeps a write set that misstates it: `from` is trusted there.
13. **Compaction's write set and cost.** `Tx` notes before every edit, so `Tx::compact`
    must note only once `BTree::compact` reports a change, to keep "a record with no
    such leaf is not added to the write set". Finding the start reads every bottom
    branch of the record before it: the cost is the tail's leaves but the whole
    record's branches.
14. **Stale text.** Section 4's paragraph on whichever of this and the throughput plan
    is built second, and section 9's `pressure.rs` row, predate throughput step 4: the
    partial flush gathers leaves in `marked_pieces`, writes them in `write_leaves` and
    puts unwritten pieces back in `write_marked_leaves`. It does merge neighbouring
    holes when it pools branches (harmless). Today's merge rule reads one leaf, the
    write set, so "branch reads only, as for the rule today" is slightly off. Step 4's
    note that it needs the client API plan's steps 2 and 3 is now met.
15. **The tidy-up.** It must also update `docs/client-api-plan.md`, which describes the
    interim end-writes (its section 7 and Implementation notes), and
    `record_end_keeping` should follow whatever the client API plan's step 5 does to
    `record_bounds_keeping`. Section 6's list of cheap end-writes leaves out
    `RecordMut::insert` at the end.

Found sound: tidy's step numbers and rules; the current append path (`choose`,
`insert_changes_leaf`, `insert_bottom`, `load_leaf`); `edit_bounds`, `check_growth` and
the walks section 3 counts; `record_start` used only by `insert_target`; the end walk
parting from the splice's at a child boundary; grafts (`Insert::Entries`, cut holes as
smaller grafts, `clone_record` in runs); `same_record`; an append reading no leaf once
`Insert::Append` loads none; the worker discarding its tree after every job and turning
an error into `Unavailable`, which justifies answering a misaligned suffix as a
conflict; `transact` resuming and never redoing, with each attempt deciding kinds
afresh; rewriting the write set reading no leaf; and no conflict between any decided
or agreed point and the client API as built.

## Implementation notes

Step 1, the prefix compare and the suffix grafts, is built (19 November 2026):

- **`same_prefix_at` is `same_record_at`'s comparison with a limit.** The collection of
  each version's pieces (`locate::record_pieces`) stops once they cover `len`, counting
  a subtree left unread by its size, and the comparison stops once `len` bytes have
  matched, a hole counting up to what is left. `same_record_at` passes no limit, so it
  works as before. The second version is collected only if the first reaches `len`.
- **For two equal roots**, `same_prefix_at` collects one version up to `len`
  (`locate::record_reaches`) instead of reading the record's length, which would read
  the branches at the record's end, past `len`.
- **`clone_suffix` also reads the branches on the way to the record's start**, one a
  level, since where `offset` lies is known only from the start. Section 5's "only the
  branches over the suffix" is that plus those. It is one walk by key, as
  `record_grafts` makes, that skips by size every child holding nothing but the record
  and ending at or before `offset` (`locate::suffix_grafts`). The walk also gives the
  record's length, so `from` gets no bounds walk of its own. A graft is never of 0
  bytes.
- **Its edge cases:** an `offset` at the source's end, a record missing from the source
  with `offset` 0, or an empty source version, grafts nothing, returns true and leaves
  nothing pending. `OutOfBounds` has a `length` of 0, as for `write`. A record missing
  from the working tree is created. Every check on `from` is made before the working
  tree is touched, so `false` and `OutOfBounds` change nothing.
- `clone_record` and `clone_suffix` share the code that splices grafts in runs
  (`BTree::graft`).
- **Tests** (`btree/tests/graft.rs`): named cases for each kind of length and offset in
  section 10; both operations against an oracle read from the dumped versions, over
  random versions that share leaves in many ways (every pair and every entry boundary
  and the bytes either side for `same_prefix_at`, 30 pairs for `clone_suffix`); the
  read checks (no branch past `len`; no branch wholly inside the prefix, past the
  record's start; no leaf read or written through the graft and its flush, also under a
  tiny budget); a read failure at every point of a graft; and section 7 by hand, a head
  and a proposal each adding after one base, merged by grafting the proposal's suffix.
  The two read checks were seen to fail without the length limit and without the skip
  by size. Under the tiny budget, branch reads are not checked: the partial flushes
  between runs, and the flush's settling, may read the working tree's untouched
  neighbours, which it shares with the source.
- **The model test** now also grafts suffixes from earlier snapshots at random, half
  the time at an entry boundary (556 grafts that added bytes over its runs), checks at
  every flush that a record untouched until a suffix was grafted after it keeps its
  prefix, and checks `same_prefix_at` against the model when it compares versions. Its
  roll grew from 110 to 116 values, so every run's sequence of calls differs from
  before.

Step 2, `BTree::append`, is built (19 November 2026):

- **The flag** is `Leaf::appended`. New appended leaves come from `Insert::Append`
  through `new_content`; `Entry::dirty_leaf` builds a leaf with a given mark and
  `Entry::is_appended_leaf` tells a dirty appended leaf. The write phase clears the
  mark when it records the leaf's block.
- **The end walk** (`locate::record_end_keeping`) sums the entries whose key is at
  most the record's, and goes into the first above it, carrying down whether the
  entry before belongs to the record. It keeps the branches it reads.
- **An append of nothing** returns at once, with no walk.
- **Tidy step 2** keeps a short hole whenever the next entry of its record is a dirty
  appended leaf, whatever comes before it. **Step 4** exempts only the merge to the
  left, as section 4 says; an appended leaf may still merge with an untouched leaf of
  its record after it, which a pure append never has.
- **The cut in `insert_bottom`** keeps the mark of the leaf it cuts also when ordinary
  bytes joined an appended leaf. That is harmless: such a leaf still starts at or after
  where the record ended.
- **Tests** are in a new file, `btree/tests/append.rs`, rather than `graft.rs`, with the
  helpers that read a record's entries moved to `tests/support.rs`: an append reads no
  leaf and goes beside a stored one, where a `write` at the end still joins it; appends
  creating records anywhere; the two tidy exemptions under eager tidying (a merge
  threshold of the leaf cap, a hole cutoff of three leaves), with `write` tidied as
  before; the mark surviving the cut past twice the cap, the flush's run of one small
  leaf, and a failed partial flush's put-back, and cleared once written (a test-only
  `appended_leaves` count); an end at a boundary two levels deep, a missing record
  there, and past every record; and a large append under a tiny budget. The model test
  now appends at random too, and checks at every flush that a record untouched but for
  appends keeps its first `L` bytes (`same_prefix_at` with the previous version).
- **Mutation checks:** each of the flag's places (both tidy exemptions, step 3, the
  write phase, new appended leaves, the cut, the put-back) and the carried end flag
  was broken in turn, and a test failed each time. The one place not covered is the
  partial flush's put-back of unwritten pieces that come before a written piece of the
  same leaf: `TestStore`'s `write_many` never answers `Ok` after an `Err`.

Step 3, the merge rule, is built (19 November 2026):

- **`Change`** is `Replaced`, `Appended { from }` and `Compacted { upto }`, and the
  write-set functions take and give `(RecordKey, Change)` pairs. `WRITE_SET_ENTRY_BYTES`
  (25) is public. A key given twice to `encode_write_set` is written once: as given if
  both are the same, as `Replaced` if they differ, which only merges when the head did
  not change the record.
- **`Records::evaluate`** follows section 7: it checks every record before changing
  anything (same record in the base and the head: taken whole; else for an append, the
  base length, the head's prefix and the proposal's prefix, cheapest first), then
  clones or grafts, then clones the write set or writes it again. Until step 5 a
  `Compacted` entry is merged only when the head did not change the record, as a
  `Replaced` one.
- **The callers moved** to `(key, Change::Replaced)`: `magoi/tx.rs` (until step 4),
  the load tool, `partition_tests.rs` (a `replaced` helper) and the partition model
  test. Two tests' expectations changed with the format: `magoi::tests::
  the_write_set_holds_exactly_the_keys_edited` now compares `(key, Replaced)` pairs, and
  `magoi::tests::handles::a_record_cut_to_nothing_is_gone_and_system_keys_open_for_reading_only`
  expects a one-entry write set of 25 bytes, not 16.
- **The partition model test** now appends as well as replaces (a third of its edits),
  declaring `Appended` from the record's length in the base, and checks each entry's
  write set against the model: for an append, `from` is the record's length before the
  entry. Over its three seeds, 10 appends landed after bytes another commit had
  appended since their base.
- **Tests:** the encoding (layout, damage, the old 16-byte format, a key given twice);
  every case of the rule on trees built by hand in `partition/merge.rs` (two and three
  appends from one base, a head that replaced, cut, removed or edited and appended the
  record, a declared append that also changed earlier bytes, both creating a record by
  appending, a `Replaced` record that only grew, a wrong `from`, appends beside records
  taken whole, an old-format write set); and on a `SimCluster` in `partition_tests.rs`,
  two clients appending from one head and an append against a head that replaced the
  record, and an old-format write set. Section 10's other merge cases are covered by
  the tests by hand, not again on a cluster.
- **Mutation checks:** dropping each of the three checks of an append, measuring where
  the bytes landed from the base instead of the head, and cloning the write set instead
  of writing it again each made a test fail. Without the check of the head's prefix the
  partition model test hung instead of failing. Corrected after a later look: the hang
  is a stall in the simulator, found with the merge broken on purpose: a stopped worker
  thread holds the simulator's turn while blocked outside it, so no thread runs again
  and nothing times out. It is not, as first written here, an assertion that fails to
  end the test: a check made to fail on purpose fails it in seconds.
  `docs/model-test-hang-plan.md` planned the investigation and fix, and its
  Implementation notes have what was found: the worker was not blocked but looping, in
  `ClusterBlockStore::next_block`, which only simulated time ended; that is fixed.
  With it fixed, the model test passed without the check of the head's prefix (its
  model put an append after whatever the record held), though three targeted tests
  failed. The model test now checks that a merged append's record still starts with
  the bytes of the commit's base, and fails without the head's check.

Step 4, the client API, is built (19 November 2026):

- **`Tx::append(key, bytes)`**, **`RecordMut::append(bytes)`** and **`Tx::appender(key)`**,
  which gives an `Appender` (exported from `magoi`) whose `Write` makes explicit
  appends: it wraps a `RecordMut` and takes every byte offered. `RecordMut` gathers an
  append run as a write run is gathered, with a flag that says which it is: an append
  applies a write run first, any write or other operation applies an append run
  first, and an append as large as the write buffer is applied as it is.
- **The write set's kinds:** the transaction keeps each key with what was done to it
  (`tx::Noted`, decided before the edit runs). One kind repeated stays; two kinds make
  the key `Replaced`. At commit, `from` is read for each appended key with
  `record_len_at` on the base.
- **Edits of no bytes note nothing** through `Tx` as through a handle: an empty
  insert or append, a delete of 0, and removing a missing record. They still check
  their bounds, so `Tx::insert` of nothing past the end is still `OutOfBounds`.
  `Tx::put` now reads the record's length before it notes the key, to tell a removal
  of a missing record; the key is still noted before the edit.
- **Tests** are in a new file, `magoi/tests/appends.rs`: the three ordinary end-writes
  are `Replaced` and write the short last leaf again, and two transactions creating a
  record by `Write` conflict; the three explicit appends (the appender through
  `io::copy` and through a `BufWriter`) are `Appended` from the base's length and keep
  the leaves before them; appends from two transactions on one base both land, with
  the second entry's write set giving where; `transact` appends; and a write run then
  an append, an append then a write, an append with an insert, and an append with a
  delete are `Replaced`, while appends made in all three ways in one transaction stay
  `Appended`. Whether leaves were kept is read with `same_prefix_at` between the two
  heads, since the cluster has no count of leaf reads; the B-tree tests count them.
  `the_write_set_holds_exactly_the_keys_edited` now checks each key's kind and the
  edits of no bytes, and the record handle model test appends at random too.
- **Mutation checks:** noting edits of no bytes, never mixing kinds, letting a write
  continue an append run, letting an append continue a write run, and declaring every
  append from 0 each made a test fail.

Step 5, compaction, is built (19 November 2026):

- **`BTree::compact(key) -> Result<bool, _>`** walks the record's bottom entries once
  (branches only, neighbouring holes joined, `locate::record_spans`) and finds the
  first *fragment*: a leaf whose size is not a whole number of full leaves, with
  another leaf straight after it. For a stored leaf that is section 8's "below the
  leaf cap"; it also covers a dirty leaf in memory over the cap, which the flush would
  cut into a full leaf and a short one.
- **It rewrites each run in pieces, each one `replace` of the same length.** A piece
  is whole entries, about a quarter of the memory budget rounded down to a whole
  number of leaves (at least one), so removing it loads no leaf. Its bytes join the
  dirty leaf the piece before left, by the ordinary insert rule, so every leaf of the
  run is full but its last. Being one splice, a piece that fails changes nothing: the
  record keeps its bytes, part of it rewritten. (Removing a whole run and inserting it
  again in pieces, as section 8 put it, would lose the bytes not yet put back if an
  insert failed.)
- **Short holes are written as zeros by `compact` itself, not left to the flush.**
  Section 8 says a hole shorter than `small_hole_cutoff` next to a rewritten run
  becomes zeros by the flush's rule. That is the outcome here too, but the flush tidies
  dirty leaves only within one pool of bottom branches, so a short hole it zeroed at a
  pool boundary would leave a short leaf before a leaf, and a second compaction would
  not be a no-op. So within the rewritten part a run is leaves and short holes, ended
  only by holes of at least the cutoff; and the rewrite starts back from the first
  fragment over the short holes, the leaves below the cap and the dirty leaves just
  before it, to the last clean full leaf or long hole, or the record's start. Those
  would otherwise be pulled in after the rewrite (the first piece's bytes join a short
  or dirty leaf before them, and the flush then fills a short hole before that leaf),
  leaving a fragment further back. That is the one place where more is rewritten than
  "from the first fragment on". (As first built it took in only the one short hole
  before the fragment; the review below found the case that left a fragment.)
- **`Tx::compact(key)`** notes the key as compacted when the compaction changed
  something, and also when it failed, since part of the record may be rewritten; one
  that changed nothing notes nothing. With any other edit of the record in the same
  transaction, before or after, the key is `Replaced`.
- **The merge case** is section 8's: taken whole if the head did not change the record;
  else if the record was `upto` long in the base and in the proposal, and the head kept
  the base's first `upto` bytes, the proposal's record is cloned and the head's suffix
  from `upto` grafted after it; else a conflict. A graft writes the write set again,
  with `upto` as it was.
- **Tests:** in `btree/tests/append.rs`, a fragmented tail packed with the leading full
  leaves kept and only the tail's leaves read; a second compaction, a record with no
  fragment and a missing one change nothing and read no leaf; long holes kept and short
  ones filled, before the first fragment too, with a short leaf before that hole; packing
  across bottom branches and their parents in a tree of height 3, also under a tiny
  budget; pending edits with a dirty leaf over the cap, and a read failure at every
  point; and a dirty leaf over the cap as the only fragment. The B-tree model test
  compacts at random and checks that a second compaction then finds nothing (675 of
  its compactions rewrote something). In `partition/merge.rs`, a compaction merging
  with an append committed meanwhile, its `upto` kept in the rewritten write set, and
  taken whole when the head did not change the record; an append on a base from before
  a committed compaction; and a wrong `upto`, a changed length and a head that changed
  the compacted bytes, each a conflict. In `magoi/tests/appends.rs`, `Tx::compact`
  declared `Compacted` and merged with an append from the same base; a compaction that
  changes nothing notes and sends nothing; a system key refused; and a compaction with
  an append, either way round, `Replaced`.
- **Mutation checks:** leaving short holes to the flush, not taking in the hole before
  the first fragment, finding fragments only below the cap, dropping the check of the
  proposal's length, and noting a compaction that changed nothing each made a test
  fail (the third only after `a_dirty_leaf_over_the_cap_is_a_fragment` was added for
  it).

Step 6, the tidy-up, is done (19 November 2026): `CLAUDE.md`'s Architecture section
describes `append`, `compact`, the `appended` mark and the tidy exemptions, the
`records` write set and merge rule, and the client API's appends and compaction; the
partition plan's section 6 and a note at the end of its Implementation notes describe
the extended `records` write set; and the client API plan's section 7, its section 9
(`record_end_keeping` should follow what its step 5 does to `record_bounds_keeping`),
its Implementation notes and a closing note describe writes at a record's end as they
now are.

After a review of the whole build (19 November 2026): two agents read the code against
this plan, one on the tree and one on the merge and the client API. Neither found wrong
bytes, a panic, a lost edit or a broken invariant. What they found, and what was done:

- **`compact` could leave a fragment once flushed.** With a short leaf, a short hole, a
  short leaf and a short hole before the first fragment in one bottom branch, the
  rewrite joined the leaf before the hole it took in, the flush then filled the hole
  before that leaf, and the leaf before that was left short with a leaf after it. The
  start now walks back as step 5's notes say. Tests:
  `short_leaves_and_holes_before_the_first_fragment_are_rewritten_with_it`, and the
  model test now checks after each flush that every record compacted since the last
  one is still packed (556 such checks over its runs). The new test fails with the
  start rule as it was.
- **`an_end_at_a_boundary_two_levels_deep` proved less for a missing record:** the end
  walk keeps the branches the apply phase needs, so a wrong `joins_record` only read
  more. It now runs under a tiny budget too, where the kept branches are dropped before
  the splice, and then a wrong flag panics (checked).
- **A long hole split across bottom branches could be filled.** Checked after the
  review: a hole of at least the cutoff whose two pieces lay under different parents,
  between two rewritten runs, came back from the flush as zeros, since the flush
  tidies each parent's branches apart and saw each piece below the cutoff; the record
  was then left with a fragment too. `compact` now enters such a hole again as one
  entry, both inside the rewrite and where it stops walking back, so it stays a hole
  (`a_long_hole_split_across_parents_stays_a_hole`, which fails without either part).
- **No test made an append fail.** `a_failed_append_leaves_the_handle_as_it_was` covers
  a gathered append run and an append applied at once failing (length and position as
  they were) and a dropped `Appender` whose bytes cannot be applied (`commit` returns the
  error).
- **Comments:** `RecordMut::apply`'s doc now covers append runs and a position a seek
  moved, and two test comments no longer claim more than their tests check.
- **Left as they are, as for writes before:** a failed apply inside `write` or
  `append` drops the gathered bytes and reports to that caller only, so a caller that
  carries on, or a `BufWriter` dropped unflushed, loses them, and one that retries an
  append that failed part way in pieces appends the first pieces twice; making every
  failed apply fail `commit` would change the client API's handling of handle errors,
  which is the user's call. A failed `Tx::compact` is noted even if it changed nothing,
  which costs at most a needless conflict. A seek into a gathered run then a failed
  apply can leave the position past the end, as for write runs.

After a final review (19 November 2026), by one more agent, of the whole working tree:
nothing serious. The three checks passed, and no test was found weakened or deleted.
What it found, and what was done:

- **`compact` can leave a fragment when the record has another pending edit before
  the first fragment.** Reproduced: with a dirty leaf of the record next to a short
  hole, ahead of a clean full leaf and then the first fragment, the walk back stops at
  the clean full leaf, and the flush then fills the hole beside the dirty leaf and
  leaves a short leaf with a leaf after it (`[5, 8, 7]`). Bytes and declarations are
  unaffected: through `Tx`, any other edit of the record makes it `Replaced`. Fixing
  it would move the agreed start rule further back. On 19 November 2026 the user chose
  not to: one short leaf in a rare case costs one more block read and one more branch
  entry, and the next compaction packs it. So the start rule stays, and the promise is
  narrowed instead: once flushed, a second compaction finds nothing to do for a record
  with no other pending edit (`BTree::compact`'s doc and `CLAUDE.md` say so). The B-tree
  model test's after-flush check, added in this work, is narrowed to match: it now
  checks only records compacted with a change and no other edit since the last flush
  (327 checks over its runs, from 556), since it could otherwise meet this case at
  random.
- **The documents disagreed on what the user accepted about `compact`.** They now say
  that the three readings put to the user were accepted, that entering a split long
  hole again as one keeps the agreed rule rather than changing it, and that the other
  items in `docs/handoff.md` section 8 fill in cases the plan leaves open.
- **The account of the hanging partition model test was wrong** (see step 3's notes,
  corrected); `docs/model-test-hang-plan.md` planned its investigation and fix, since
  done, and `CLAUDE.md` and the handoff list it.
- **The tests of a write set in the old 16-byte format were renamed** (19 November
  2026): they check that a write set that does not decode is a conflict with no
  detail, and their names now say that. No code ever read the old format.
- **No test checked that a failed append or compaction is noted with its kind.**
  `a_failed_append_or_compaction_is_noted_as_one` does, with a test-only
  `Tx::noted_kind`.

### After the client API plan's step 5

Built on 19 November 2026. The point left open in section 11 (step 6) and in the review
(item 15), that
`record_end_keeping` should follow what that step does to `record_bounds_keeping`, is
met: `record_bounds_keeping` is now one walk, and its end half is `end_keeping`, the walk
`record_end_keeping` takes from the root, so an append's walk and an edit's walk to the
end are the same code. `record_end_keeping` itself did not change. `compact` reads its
runs through `BTree::read`, whose bounds now take one walk, not two.
