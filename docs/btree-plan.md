# Record B*-tree: implementation plan

This is a plan for a modified B*-tree that stores variable-length records on top of the
existing `BlockStore`. It is implemented in `src/btree.rs` and `src/btree/`. Where the
code departs from the plan, [Implementation notes](#implementation-notes) says so.

Decisions that came from you are marked **(decided)**. Everything in
[Assumptions to confirm](#assumptions-to-confirm) is my choice and is cheap to change
before coding starts.

## 1. What the tree does

A record is an arbitrary run of bytes identified by a 128-bit key.

| Operation | Behaviour |
| --- | --- |
| `write(key, offset, bytes)` | Inserts `bytes` at `offset`. Existing bytes from `offset` onward move forward by `bytes.len()`, so the record grows by `bytes.len()`. **(decided)** |
| `replace(key, offset, length, bytes)` | Removes the `length` bytes that start at `offset` and puts `bytes` in their place. The two lengths can differ. **(decided)** |
| `shift(key, offset, amount)` | `amount > 0`: opens a gap of `amount` bytes at `offset`. The gap reads as zeros and is stored as a hole. `amount < 0`: deletes the `-amount` bytes that end at `offset`, so the tail moves backward. **(decided)** |
| `read(key, offset, length)` | Returns `length` bytes starting at `offset`, including changes not yet flushed. |
| `flush()` | Writes every pending change to the block store and produces a new version of the tree. **(decided)** |
| `discard()` | Throws away every pending change and returns to the last flushed version. |

`replace` is the general editing operation. `write` is a `replace` that removes nothing,
and a backward shift is a `replace` that inserts nothing. Note the two conventions:
`replace` removes forward from `offset`, while a backward shift removes the bytes that
end at `offset`.

Rules that follow from those decisions:

- `offset` must be between 0 and the record's length inclusive. Anything else is an
  `OutOfBounds` error. **(decided for `write`)** For `replace`, `offset + length` must
  also be within the record.
- A backward shift larger than `offset` is an error. **(decided)**
- A record that shrinks to 0 bytes is removed from the tree. **(decided)** So a missing
  record and an empty record are the same thing: `write(key, 0, bytes)` on an unknown key
  creates it.

### Edits are lazy **(decided)**

`write`, `replace` and `shift` change the tree in memory only. They write nothing to the
block store, do no balancing and do not tidy leaves. `flush` does all of that at once:
it plans the splits and merges for everything that was touched, then writes the result.

Two things can write to the store before a flush:

- **Memory pressure.** When pending changes exceed a memory budget, the oldest of them
  are written out early. This is a *partial flush*. It writes leaves first, and it does
  not leave a valid tree in the store. Only a full flush has to. **(decided)**
- So a record larger than memory can be written, as long as its oldest leaves can be
  written out while the rest is still arriving. **(decided)**

### Sparse records **(decided)**

A forward shift does not store zero bytes. It adds a *hole*: a stretch of the record that
has a length, takes no block in the store and reads as zeros. This is the same idea as a
sparse file. `shift(key, 0, 1 << 40)` on a new key creates a one-terabyte record that
costs a single branch entry.

- `write` into a hole inserts, as it does anywhere else. The hole is split in two around
  the new bytes and the record grows.
- `replace` over part of a hole fills it in. The hole shrinks by `length` and the bytes
  take its place.
- A hole counts toward the record's length and toward every size in the tree.

### Old versions are kept **(decided)**

The tree never calls `free`. Each flush produces a new root, and the previous root still
describes the complete previous version. That is what makes snapshots possible. A
snapshot is a flushed version.

## 2. Stored structure

This section describes the tree as it exists in the block store after a flush.

### Leaves

A leaf is one block holding between 1 and 4096 raw bytes of one record. It has no header,
so nothing in the block says which record it belongs to or that it is a leaf. The parent
branch knows both.

### Branches

A branch is one block holding a small header and a list of entries. Each entry describes
one child, in your layout:

```
[[child ref][child size]] [key]   [[child ref][child size]] [key]   ...
```

| Field | Width | Meaning |
| --- | --- | --- |
| child ref | 16 bytes | `BlockKey` of the child block |
| child size | 8 bytes | total record bytes under that child, holes included |
| key | 16 bytes | highest record key found under that child |

For a child that is a leaf, the key is the key of the record the leaf belongs to and the
size is the leaf's length. A record made of 6 leaves has 6 consecutive entries with the
same key. **(decided)**

Entries are ordered by key, and entries with the same key are ordered by their position
in the record. **(decided)** Keys alone never identify a position inside a record: sizes
do.

A branch whose children are leaves is called a *bottom branch* below. All leaves are at
the same depth.

### Holes

A hole is an entry in a bottom branch that has a key and a size but no child block. It
sits among the leaf entries of its record, in position order, and can be any size from
1 byte up. It is not limited by the leaf cap.

Within one bottom branch, two holes of the same record are never next to each other.
They are always combined, which costs nothing because no block is involved. This holds
in memory as well as in the store.

### Block encoding

Integers are little-endian.

```
branch block:  [level: u8] [reserved: u8 = 0] [count: u16]   then count x 40-byte entries
entry:         [child ref: u128] [child size: u64] [key: u128]
leaf block:    raw record bytes
```

`level` is 0 for a bottom branch and one more than its children otherwise. It is how the
code knows whether a child ref points at a leaf or at another branch.

A hole is marked by the top bit of `child size`. When that bit is set, the remaining 63
bits are the hole's length and `child ref` is zero. The bit is only allowed in a bottom
branch. To keep it unambiguous, the total size of a tree must stay below 2^63 bytes, and
an operation that would exceed that fails with `TooLarge`. See assumption 8 for the
alternatives.

A branch of `n` entries is a block of `4 + 40 * n` bytes.

### Size caps **(decided: configurable)**

The block store has no fixed block size, so all three caps are settings of the tree:

| Cap | Default | Block size at the default |
| --- | --- | --- |
| Leaf size | 4096 bytes | 4096 bytes |
| Entries in a branch (`MAX`) | 102 | 4084 bytes, the most that fits in 4096 |
| Entries in the root (`ROOT_MAX`) | 136 | 5444 bytes |

The root's cap is larger than a branch's on purpose. Section 5 explains why and gives the
rule that ties the two together.

Where the rest of this plan says 4096 for a leaf, 102 for a branch or 136 for the root,
read it as the configured cap.

### Root and empty tree

- The root is always a branch, even for a tree holding one small record, because only a
  branch entry can say which key a leaf belongs to.
- An empty tree has no blocks at all. Its root is `None`.
- Each flush that has something to write produces a new root block. The handle holds the
  key of the last flushed root, and that is the only place it lives for now. A later
  disk backend will need somewhere durable to keep it.
- The total size of the database is the sum of the child sizes in the root. **(decided)**
  With holes this is the logical size: the bytes a reader can see, not the bytes stored.

### Worked example

Record 10 is 9192 bytes long and spans two bottom branches:

```
root (level 1):  [[B1][8692]] [key 10]   [[B2][6596]] [key 30]

B1 (level 0):    [[L1][ 500]] [key  5]   [[L2][4096]] [key 10]   [[L3][4096]] [key 10]
B2 (level 0):    [[L4][1000]] [key 10]   [[L5][ 300]] [key 20]   [[L6][4096]] [key 30]   [[L7][1200]] [key 30]
```

Total size is `8692 + 6596 = 15288`. This example is reused below and should become a
test fixture.

The example uses small branches so it fits on a page. It is a legal tree with a branch
cap of 4, a root cap of 4 and a leaf cap of 4096, and the fixture should use that config.
At the default caps B1 and B2 would be far below the minimum of 68 entries.

## 3. Finding a position

Think of every record laid end to end in key order, holes included. A byte's *absolute
position* is its offset in that sequence. Because every branch entry carries its child's
size, moving to an absolute position is a plain walk from the root: at each branch, skip
children while subtracting their sizes, then step into the child that contains the
position.

An offset inside a record becomes an absolute position by adding the record's start. Two
more walks give the record's start and end:

- **Start of record K** is the number of bytes belonging to keys lower than K. At each
  branch, add the sizes of entries whose key is lower than K, then step into the first
  entry whose key is K or higher. At a bottom branch, stop.
- **End of record K** is the same walk using "K or lower" and "higher than K".

If a walk finds no entry to step into at the root, every key in the tree is below the
one sought and the answer is the total size. On an empty tree both walks return 0.

The record's length is end minus start. A length of 0 means the record does not exist.

In the worked example, for `read(10, 8500, 100)`:

1. Start: in the root, B1's key is 10, so step in with 0 bytes skipped. In B1, L1 has
   key 5, so skip 500. Start is 500.
2. End: in the root, B1's key is 10, so skip 8692 and step into B2. L4 has key 10, so
   skip 1000. L5 has key 20, stop. End is 9692, so the length is 9192.
3. Absolute position is `500 + 8500 = 9000`. In the root, B1 covers 0 to 8692, so step
   into B2 at local position 308. L4 covers 0 to 1000, so the answer is bytes 308 to 408
   of L4.

The start and end walks are needed because a branch entry only records the highest key
below it. When a record's first leaves sit at the tail of one child and continue into the
next, the amount in the first child is only known by walking down to it.

Each operation therefore makes up to three walks of the tree height before it does
anything else. They can be fused into one walk later, when both the start and end fall
under the same child. That is an optimisation and not part of the first version. (Since
done: Implementation notes, note 16.)

These walks work the same on the stored tree and on the working tree in memory, because
sizes and keys are kept correct in both.

## 4. The working tree

Between flushes the tree lives partly in memory. This is the *working tree*. It starts
as nothing but the last flushed root, and edits pull the parts they touch into memory.

### What is in memory

A child of an in-memory branch takes one of three forms:

- **stored**: a `BlockKey`. The child is in the block store and not in memory.
- **hole**: a size and nothing else.
- **in memory**: a branch with its entry list, or a leaf as a byte buffer.

An in-memory node is *clean* if it is identical to the block it was loaded from, and
*dirty* if it has been changed or has never been written. An edit makes every node on
its path dirty, up to and including the root, because their sizes change.

### Relaxed limits

The working tree is allowed to be out of shape. Only three things always hold:

- **Sizes and keys are correct in every entry.** Each edit updates them along its path.
  This is what keeps the walks in section 3 working on pending changes.
- **All leaves are at the same depth.**
- **Two holes of the same record are never side by side in one branch.** An edit that
  brings two together combines them on the spot. Without this, a partial flush could
  write a bottom branch that breaks the rule in section 2.

Everything else waits for a flush:

- A dirty branch may hold anything from 1 to `2 * MAX` entries. There is no minimum.
- A dirty leaf buffer may hold anything from 1 byte to twice the leaf cap.
- Any block that is still referred to as *stored* is a legal block on its own (section
  2), but the tree as a whole is not legal until the next flush.

### Edits

Every edit is the same internal operation, a *splice*: at an absolute position, remove
some bytes of record K and put something in their place.

| Public call | Removes | Puts in |
| --- | --- | --- |
| `write(key, offset, bytes)` | nothing | `bytes` |
| `replace(key, offset, length, bytes)` | `length` bytes from `offset` | `bytes` |
| `shift(key, offset, +n)` | nothing | a hole of `n` |
| `shift(key, offset, -n)` | `n` bytes from `offset - n` | nothing |

A splice is a removal, then an insert at the same position. Either half may be empty.
Both are changes to memory only.

**Loading.** An edit reads from the store the branches on its path and the leaves it has
to change, and keeps them in memory. It works out and reads everything that both halves
of the splice need before it changes anything, so a failed read leaves the working tree
as it was. A `replace` is never left half applied.

**Removing a range.** The walk follows both ends of the range at once. At each branch:

- A child that lies wholly inside the range is taken out of the entry list. It is not
  read and nothing beneath it is visited, however large it is.
- A child partly inside the range is loaded and the walk continues into it. There are
  at most two of these per branch, one at each end of the range.

At the bottom level, a leaf partly inside the range is loaded as a buffer and trimmed,
and a hole partly inside the range has its size reduced. A branch left with no entries
is taken out of its parent. Two holes of the same record that the removal leaves side
by side in one branch are combined.

No balancing happens here, which is why following both ends at once is safe. The nodes
along the two paths may be left with very few entries. The flush puts that right.

**Inserting.** The walk goes to one bottom branch. At each branch, pick the first child
whose range reaches the position. If the position is exactly at that child's end, the
child's key is lower than K and there is a next child, pick the next child at local
position 0 instead. This rule keeps new bytes for K from being attached to the end of an
earlier record's leaf.

At the bottom branch the same rule selects one entry and a local offset in it:

- **The entry's key is not K.** Then K has nothing here yet. The new content stands
  alone, before or after the selected entry depending on whether the local offset is 0
  or the entry's size.
- **The entry is a leaf of K and the offset is inside it.** The leaf is loaded as a
  buffer. Bytes are inserted into the buffer. A hole splits the buffer in two and goes
  between the halves.
- **The entry is a leaf of K and the offset is at its edge.** If the leaf is below the
  leaf cap and the new content is bytes, the leaf is loaded and the bytes are added to
  its buffer, which keeps appended records fully packed. Otherwise the leaf is left
  alone and the new content goes beside it as a new entry.
- **The entry is a hole of K.** New bytes split it into two holes around the offset. A
  new hole just makes it larger.

On an empty tree the working tree gains an in-memory root holding the new content.

**Keeping nodes a workable size.** Laziness must not make edits slow, so two splits
happen in memory. Neither reads or writes a block.

- A leaf buffer that passes twice the leaf cap is cut into full-size buffers with the
  remainder last.
- A branch that passes `2 * MAX` entries has its first `MAX` entries moved into a new
  branch beside it, and again until it holds `2 * MAX` or fewer. A large insert can add
  thousands of entries at once, so this can repeat many times. The parent gains an entry
  for each new branch and may then need splitting itself. At the root, a new root is
  added above.

Both produce pieces that are legal blocks on their own. That matters for partial
flushes (section 6): in a long append, the pieces left behind are full leaves and full
branches that can be written out as they stand.

**Cost.** An edit reads at most the three walks (two since note 16 of the
Implementation notes) plus the leaves at the edges of its range, and writes nothing. Editing the same place twice reads nothing the second time.

## 5. Flush

A flush turns the working tree into a legal stored tree and makes it the current
version. It has three phases:

1. **Plan.** Decide the final shape of every dirty node: how leaves are cut and merged,
   and how branch entries are split, merged and shared between siblings. This phase
   reads blocks where it needs a neighbour, but writes none. It rearranges nodes in
   memory without changing what any record contains.
2. **Write.** Write every dirty node, children before parents, so that each parent can
   record its children's keys. The root is written last.
3. **Publish.** The handle's root becomes the new root.

A flush with no pending changes does nothing and returns the current version.

### Leaves and holes

At the bottom level, planning works on the entries of one record that sit next to each
other. Stored leaves that no edit touched are left exactly as they are, with one
exception in step 4.

Leaves have a hard maximum and no hard minimum:

- **Maximum.** No leaf exceeds the leaf cap. A run of bytes over the cap is cut into
  full leaves followed by one leaf with the remainder. For example, 5000 bytes become
  leaves of 4096 and 904.
- **Minimum.** Any size from 1 byte up is legal. A leaf never borrows bytes from a
  neighbour to even out their sizes, because that rewrites a second leaf without
  removing one.

Two settings control how much a flush tidies:

- **Merge threshold**, by default half the leaf cap (2048). It decides when a flush is
  allowed to disturb a stored leaf that no edit touched.
- **Small-hole cutoff**, by default the leaf cap (4096). A hole shorter than this is not
  worth splitting a leaf for.

The steps, in order:

1. **Holes next to holes** of the same record are combined. Within one branch the edits
   have already done this. The step matters where balancing joins the entries of two
   bottom branches.
2. **A hole shorter than the small-hole cutoff that is next to a dirty buffer** is
   turned into zero bytes and joined to it. So a 10-byte gap opened in the middle of a
   leaf ends up as one run of bytes, not as two leaves with a hole between them. A short
   hole between two untouched stored leaves stays a hole, since that costs one entry and
   no block.
3. **Dirty buffers that are next to each other** are joined and cut again as one run.
   They are going to be written anyway, so this costs nothing.
4. **A dirty leaf below the merge threshold** looks at its left neighbour and then its
   right neighbour. If the neighbour is a stored leaf of the same record and the two
   fit in one leaf, the neighbour is read and they are merged. If the leaf merged to the
   left and is still below the threshold, it tries the right neighbour as well.

The check in step 4 uses the sizes already held in the branch entries, so a neighbour is
only read when it is going to be merged.

So a shift that trims a leaf from 4096 to 4006 bytes causes that one leaf to be
rewritten at the flush and nothing else: 4006 is above the threshold, and the leaves
after it are neither read nor rewritten. A shift that trims a leaf to 300 bytes merges
it into a neighbour of 3000, and leaves it alone between two neighbours of 4000.

Because a flush sees everything that was touched, these steps also apply across the
boundary between two bottom branches whenever balancing joins their entries.

### Balancing limits (B*-tree) **(decided)**

Limits on the stored tree, shown with the default caps:

- Every branch except the root has between `MIN` and `MAX` entries, where
  `MIN = floor(2 * MAX / 3)`. By default that is 68 to 102.
- The root has at most `ROOT_MAX` entries. It has at least 1 when it is a bottom branch
  and at least 2 otherwise.
- `ROOT_MAX` must be at least `2 * MIN`. The default is exactly `2 * MIN = 136`.

These limits count entries. They apply to bottom branches too, where each entry is a
leaf or a hole.

**Why the root is larger.** An ordinary branch that overflows shares entries with a
sibling, and two full siblings split into three, which leaves each about two-thirds full.
The root has no sibling, so it must split alone into two. Splitting a root of 103 entries
would give two branches of about 51, below `MIN`. Splitting a root of 137 gives 68 and
69. `ROOT_MAX >= 2 * MIN` is exactly the condition that makes a root split legal.

### Settling

Planning calls a node *settled* when its final contents are decided and legal. Stored
nodes and clean nodes are settled already. Dirty nodes are not. Any later edit to a
settled node makes it unsettled again. That matters after a failed flush, where nodes
were planned but not all were written.

To settle the entries of a branch, take each run of neighbouring unsettled children in
turn:

1. Settle each child's own entries first. At the bottom level this is the leaf and hole
   tidying above.
2. Join the entries of every child in the run, in order, into one *pool*. Then settle
   the pool itself. At the bottom level that tidies across the joins. Higher up it deals
   with a node that was carried up by step 6.
3. Let `k = ceil(pool / MAX)`, the fewest nodes that can hold the pool.
4. If the pool is empty, the run is removed. If splitting the pool evenly into `k` nodes
   gives each at least `MIN` entries, the run is replaced by those `k` settled nodes.
   Either way this run is done.
5. Otherwise take the run's neighbour in this list, on the right if there is one and
   otherwise on the left. Read it if it is stored, add its entries to the pool on the
   correct side, and go back to step 2. Two settled neighbours are always enough to make
   a pool legal, so this ends quickly.
6. If there is no neighbour left, the pool holds everything in this list and still
   cannot form legal nodes. The run is replaced by one in-memory node holding the pool,
   and that node is *carried up* unsettled. It is settled later, in step 2, when the
   branch that owns this list is itself pooled with its siblings and the carried node
   gains neighbours.

This one procedure covers every classic B*-tree case:

| Situation | Pool | Result |
| --- | --- | --- |
| Dirty child within limits, alone | the child | 1 node, no sibling read |
| Child one over, sibling has room | child + 1 sibling | 2 nodes: redistribution, no split |
| Child one over, sibling full | child + 1 sibling | 3 nodes: the 2-to-3 split |
| Child too small, sibling small | child + 1 sibling | 1 node: merge |
| Child too small, sibling large | child + 1 or 2 siblings | 2 nodes (borrow, or the 3-to-2 merge), or 3 nodes when both siblings are near full |
| Child empty | nothing | entry removed |
| Several dirty children side by side | all of them | spread evenly over the fewest nodes |
| Bulk insert, many times `MAX` | the run | many nodes, each over two-thirds full |
| No sibling under this parent | everything under the parent | carried up (step 6) |

`MIN` is rounded down so that two settled neighbours are enough for small values of
`MAX` as well, which the tests rely on. `MAX` must be at least 4.

Because keys repeat, a split or merge can fall in the middle of one record's run of
entries. That is safe. Settling only ever moves a contiguous run of entries between
neighbours, so the order is kept, and nothing in section 3 assumes a record stays under
one branch.

**At the root.** After the root's entries are settled:

- Empty: the tree is now empty and the root becomes `None`.
- One child, carried up unsettled: its entries become the root's own entries, one level
  lower. The tree shrinks by a level and these rules are applied again. The entries
  always fit, because a carried node holds fewer than `2 * MIN`.
- One child, settled, and the level is above 0: that child becomes the root, and the
  tree shrinks by a level.
- More than `ROOT_MAX` entries: split evenly into `ceil(n / MAX)` nodes and treat their
  entries as the list for a new level above. Each node gets at least `MIN` entries,
  because the list held more than `2 * MIN`. Repeat until the list fits in `ROOT_MAX`.
  The tree grows by one level each time round.
- Otherwise: the list is the new root.

### Examples

**A small write.** In the worked example of section 2, `write(10, 8500, [512 bytes])`
loads the root, B2 and L4, and L4 becomes a 1512-byte buffer. Nothing is written. The
flush then writes a new L4 of 1512 bytes, a new B2 with size 7108 and a new root. The
old L4, B2 and root stay in the store. With B1 and the untouched leaves, which both
versions share, they are still the complete previous version.

**A removal across branches.** Branch cap 4, root cap 4, leaf cap 8, so `MIN` is 2.
Record 7 is 112 bytes in fourteen full leaves, two per bottom branch:

```
root (level 2):  P1 = B1 B2      P2 = B3 B4 B5      P3 = B6 B7      (each B is 16 bytes)
```

`shift(7, 100, -64)` removes bytes 36 to 100.

- **The edit.** P2 and P3 are loaded. B4, B5 and B6 are wholly covered and are dropped
  without being read. B3 is loaded: its first leaf is trimmed to a 4-byte buffer and its
  second is dropped. B7 is loaded: its first leaf is trimmed to a 4-byte buffer. In
  memory, P2 now holds only B3, which holds one buffer. P3 holds only B7, which holds a
  buffer and a stored leaf. Nothing has been written.
- **The plan.** P2 and P3 are a run under the root. Settling P2's entries finds B3 with
  one entry and no sibling, so B3 is carried up. Settling P3's entries finds B7 with two
  entries, which is legal. The pool for the run is then `B3 B7`, and settling it gives
  B3 a neighbour: B3 and B7 are pooled, the two 4-byte buffers are now side by side and
  are joined into one full leaf, and the result is one bottom branch `B37` of two
  leaves. The pool is down to one entry, so the root's other child P1 is read and added,
  giving `B1 B2 B37` as one branch. That leaves the root with a single settled child,
  which becomes the root.
- **The write.** Three blocks: the joined leaf, `B37` and the new root.

The result is a level 1 root over three bottom branches, holding 48 bytes. The two
trimmed leaves began in different bottom branches and ended as one full leaf.

**Carried up through two levels.** Same caps. Record 7 is 128 bytes in sixteen leaves
under a level 3 root:

```
root (level 3):  G1 = P1 P2      G2 = P3 P4
                 P1 = B1 B2      P2 = B3 B4      P3 = B5 B6      P4 = B7 B8
```

`shift(7, 64, -56)` removes bytes 8 to 64. After the edit G1 holds only P1, P1 holds
only B1, and B1 holds one stored leaf. At the flush, B1 has no sibling under P1 and is
carried up. P1 then has no sibling under G1 and is carried up too. Under the root, G1 is
pooled with G2, which is read. That gives P1 the neighbour P3, which is read, and that
in turn gives B1 the neighbour B5, which is read. B1 and B5 become one bottom branch of
three leaves, P1 and P3 become one branch, and G1 and G2 become one branch, which
becomes the root. Three blocks are written and the tree is one level shorter.

**A pool that is too big for one node and too small for two.** With the default caps, a
branch N is left with two children holding 80 and 40 entries. Their pool of 120 is over
`MAX` (102) and under `2 * MIN` (136), and N has no third child, so a node of 120
entries is carried up. When N is pooled with its sibling, the carried node gains a
neighbour of, say, 90 entries. The pool of 210 is split into three nodes of 70.

### Blocks and old versions

- `free` is never called, by a flush or by anything else. **(decided)**
- Every earlier flushed root stays readable for as long as the store exists.
- The store grows with each flush, by the dirty leaves plus one path of branches for
  each region that was touched. Reclaiming the blocks of versions nobody needs is later
  work (section 13).
- A flush writes each dirty node once, however many edits passed through it.

## 6. Memory pressure

### The budget

A setting gives the amount of memory the working tree should use. A leaf buffer counts
as its length and each entry of an in-memory branch counts as 40 bytes, clean or dirty.
The budget is checked at the start of every edit, and between the pieces of a large
write. When the working tree is over the budget, nodes are written out or dropped until
it is down to half the budget.

After a full flush, the nodes that were written stay in memory as clean nodes. They are
dropped when memory is next needed.

### What goes first **(decided: leaves before branches)**

1. **Clean nodes** are dropped from memory, least recently used first. Nothing is
   written. They can be read again if needed.
2. **Dirty leaf buffers** are written, least recently edited first. A buffer over the
   leaf cap is cut into full leaves and a remainder. Nothing else is done to it: it is
   not merged with its neighbours and the merge threshold does not apply. The entry in
   its bottom branch becomes a stored reference. The bottom branch stays in memory.
3. **Dirty branches**, only if that was not enough, least recently edited first. A
   branch can be written only when all its children are stored or holes, it is not the
   root, and it has at least `MIN` entries. If it has more than `MAX`, its first `MAX`
   entries are written as one branch and the rest stay in memory.

The result is not a valid tree and is not meant to be. Leaves written this way hang
from branches that exist only in memory, and those branches are still out of shape. No
root is written and nothing is published. The next full flush produces the valid tree.

You allowed partial flushes to write anything. The plan uses that for leaves, which are
written as they stand. Branches are still only written when they are legal blocks on
their own. That way a flush never has to go back and repair a block that is already in
the store, and branches are about 1% of the data.

### A record larger than memory

Appending a large record with a small budget goes like this:

1. Bytes arrive and fill leaf buffers. Each buffer that passes twice the leaf cap is cut
   into full buffers.
2. The budget is reached. The oldest buffers, at the front of the record, are written
   as full leaves. Their entries become stored references, which are 40 bytes each.
3. The bottom branch holding those references passes `2 * MAX` entries and its first
   `MAX` are moved into a branch of their own. That branch is full and all its children
   are stored, so it can be written when memory is needed again.
4. This repeats level by level. What stays in memory is the newest buffers and the
   right-hand edge of the tree.
5. The final flush writes what is left and the root.

A single `write` call with more bytes than a quarter of the budget is applied in pieces
of that size, so the budget is checked along the way.

### Limits

- **The budget is a target, not a hard limit.** The root, branches with fewer than
  `MIN` entries and branches with children still in memory cannot be written early.
  Many small removals scattered over a region far larger than the budget leave many
  small dirty branches of this kind, and memory can then exceed the budget until the
  next flush. A full flush always brings it back down.
- **Editing something that was written early leaves a block behind.** If a leaf or
  branch is written by a partial flush and then changed again before the full flush,
  the early block is no longer referred to by anything. It is not freed. The same
  happens to early blocks when pending changes are discarded. See assumption 1.

## 7. Reading and snapshots

`read`, `record_len` and `total_len` work on the working tree, so they see pending
changes. A read walks the tree once, visiting only children whose range overlaps the
requested bytes. It takes the overlapping part of each leaf, from memory or from the
store, and zeros for the overlapping part of each hole.

A read does not keep what it loads. Only edits bring nodes into memory.

`read` returns a buffer of the requested length, so reading a large hole allocates that
much memory. If the allocation fails, `read` returns `TooLarge` and does not abort.

**Snapshots.** A snapshot is a flushed root. `flush` returns the snapshot it produced,
and `snapshot()` returns the last flushed one without flushing. Neither includes
changes made since. Taking a snapshot costs nothing, because the blocks it needs are
never freed. The read-only calls each have a form that takes a snapshot and reads that
version straight from the store. Two versions share every block that did not change
between them.

This plan stops there. It does not include going back to an older snapshot, changing a
snapshot, or releasing one to reclaim space.

## 8. Failures

Every block store call can fail. What each failure leaves behind:

| Where | What happens |
| --- | --- |
| A read during an edit | The edit reads everything before it changes anything, so the working tree is unchanged and the error is returned. |
| A write during a partial flush | Each node is recorded as stored as soon as its write succeeds. The node that failed stays dirty in memory. The edit that triggered the partial flush is not applied and the error is returned. No record's contents change. |
| A large `write` applied in pieces | Pieces already applied stay pending. The error is returned, and the caller can `discard()`. |
| A read during the plan phase of a flush | Planning only rearranges nodes in memory, one complete step at a time, so the working tree still holds the same contents. Nothing has been written. The flush can be retried. |
| A write during the write phase of a flush | Nodes already written are recorded as stored. Nothing is published. The flush can be retried and carries on from where it stopped. |

`discard()` makes no block store calls and cannot fail. Dropping a tree with pending
changes loses them. There is no flush on drop, because it could not report an error.

## 9. Public API

Proposed signatures:

```rust
pub struct RecordKey(u128);            // newtype, so it cannot be confused with BlockKey
pub struct Snapshot { /* root: Option<BlockKey> */ }   // Copy

pub struct BTree<S: BlockStore> { /* store, last flushed root, working tree, config */ }

impl<S: BlockStore> BTree<S> {
    pub fn new(store: S) -> Self;                                   // default config
    pub fn with_config(store: S, config: BTreeConfig) -> Result<Self, BTreeError>;
    pub fn open(store: S, root: Option<BlockKey>, config: BTreeConfig) -> Result<Self, BTreeError>;
    pub fn root(&self) -> Option<BlockKey>;                         // the last flushed root

    // Edits: memory only, apart from partial flushes under memory pressure.
    pub fn write(&mut self, key: RecordKey, offset: u64, bytes: &[u8]) -> Result<(), BTreeError>;
    pub fn replace(&mut self, key: RecordKey, offset: u64, length: u64, bytes: &[u8]) -> Result<(), BTreeError>;
    pub fn shift(&mut self, key: RecordKey, offset: u64, amount: i64) -> Result<(), BTreeError>;

    pub fn flush(&mut self) -> Result<Snapshot, BTreeError>;
    pub fn discard(&mut self);
    pub fn has_pending(&self) -> bool;
    pub fn memory_used(&self) -> usize;

    // These see pending changes.
    pub fn read(&self, key: RecordKey, offset: u64, length: u64) -> Result<Vec<u8>, BTreeError>;
    pub fn record_len(&self, key: RecordKey) -> Result<u64, BTreeError>;
    pub fn total_len(&self) -> Result<u64, BTreeError>;
    pub fn verify(&self) -> Result<(), BTreeError>;   // the working tree, under the relaxed limits

    // These read one flushed version.
    pub fn snapshot(&self) -> Snapshot;               // the last flushed version
    pub fn read_at(&self, at: Snapshot, key: RecordKey, offset: u64, length: u64) -> Result<Vec<u8>, BTreeError>;
    pub fn record_len_at(&self, at: Snapshot, key: RecordKey) -> Result<u64, BTreeError>;
    pub fn total_len_at(&self, at: Snapshot) -> Result<u64, BTreeError>;
    pub fn verify_at(&self, at: Snapshot) -> Result<(), BTreeError>;   // every stored-tree limit
}

pub struct BTreeConfig {
    pub max_leaf_size: usize,        // bytes, default 4096
    pub leaf_merge_threshold: usize, // bytes, default half of max_leaf_size; 0 turns neighbour merging off
    pub small_hole_cutoff: usize,    // bytes, default max_leaf_size; 0 keeps every hole as a hole
    pub max_branch_entries: usize,   // MAX, default 102
    pub max_root_entries: usize,     // ROOT_MAX, default 2 * MIN = 136
    pub memory_budget: usize,        // bytes, default 64 MiB
}

impl BTreeConfig {
    // Sets the two caps and derives the other fields from them. The budget keeps its default.
    pub fn new(max_leaf_size: usize, max_branch_entries: usize) -> Self;
}

pub enum BTreeError {
    Store(BlockStoreError),
    InvalidConfig(&'static str),
    OutOfBounds { key: RecordKey, offset: u64, length: u64, record_len: u64 },
    TooLarge,                // the tree would reach 2^63 bytes, or a read buffer cannot be allocated
    Corrupt(&'static str),   // a block that does not decode, or a broken limit
}
```

`with_config` and `open` reject a config with `InvalidConfig` unless:

- `max_leaf_size` is at least 1
- `leaf_merge_threshold` is no more than `max_leaf_size`
- `max_branch_entries` is at least 4
- `max_root_entries` is at least `2 * floor(2 * max_branch_entries / 3)` and no more
  than 65535, the most the `count` field can hold
- `memory_budget` is at least 4 times `max_leaf_size`

The merge threshold, the small-hole cutoff and the memory budget are tuning choices, not
limits on the tree. They can differ each time a tree is opened and no check covers them.

A tree must be reopened with the caps it was built with. The caps are not stored in any
block, so `open` cannot check this. Calling `verify_at` after `open` will catch a
mismatch that breaks a limit.

Tiny settings are also what makes the tests practical. `BTreeConfig::new(8, 4)` gives
8-byte leaves, a merge threshold of 4, a small-hole cutoff of 8, 4 entries per branch
and 4 in the root. With that, a few hundred bytes of data reach deep trees, splits and
merges. Setting `memory_budget` to 256 on top of that forces a partial flush every few
edits, while leaving room for the path of branches an edit holds.

The `BlockStore` trait is not changed.

## 10. Files

Following the existing `block_store.rs` plus `block_store/` layout:

| File | Contents |
| --- | --- |
| `src/btree.rs` | Module docs, `BTree`, `RecordKey`, `Snapshot`, `BTreeConfig`, `BTreeError`, the public operations |
| `src/btree/node.rs` | `Entry`, the child reference type (stored, hole or in memory), in-memory nodes, encode and decode |
| `src/btree/access.rs` | The block access type: the only code that calls the `BlockStore` |
| `src/btree/locate.rs` | Record start and end walks, position walk, `read`, on both the working tree and a stored version |
| `src/btree/edit.rs` | Splice: removing a range, inserting, loading, the two in-memory splits |
| `src/btree/flush.rs` | Plan (leaf and hole tidying, settling, root rules), write, publish |
| `src/btree/pressure.rs` | Memory accounting and the partial flush |
| `src/btree/verify.rs` | The checkers for the working tree and for a stored version |
| `src/lib.rs` | Add `pub mod btree;` |

Where to cut a run of bytes, whether two leaves merge and how a pool is spread across
nodes are plain functions over entry lists and sizes, with no block access. That keeps
them testable on their own.

## 11. Tests

**Stored-tree checker (`verify_at`).** Walks one flushed version and checks:

- every entry's size equals the sum of sizes beneath it, and its key equals the highest
  key beneath it
- keys never decrease from one entry to the next
- every leaf is between 1 and `max_leaf_size` bytes and matches its entry's size
- every hole is at least 1 byte, has a zero child ref and is in a bottom branch
- no two holes of the same record are next to each other in one bottom branch
- levels decrease by one per step, and all leaves and holes are at the same depth
- the entry-count limits from section 5, for branches and for the root

**Working-tree checker (`verify`).** Checks the relaxed limits of section 4: sizes and
keys correct, keys in order, equal depth, no two holes of one record side by side in a
branch, the in-memory size limits, and that every block referred to as stored is a legal
block on its own.

**Model test.** Run a long sequence of pseudo-random `write`, `replace`, `shift`,
`read`, `flush` and `discard` calls against both the tree and a
`BTreeMap<u128, Vec<u8>>`, where a hole is ordinary zero bytes in the model. The model
keeps a second copy as of the last flush, for `discard`. Compare results, record lengths
and the total length after every step. Call `verify` after every edit and `verify_at`
after every flush. Details:

- Use a small hand-written generator with a fixed seed, since the crate has no
  dependencies.
- Run it at several small branch caps (4, 5, 6, 7) and small leaf sizes to cover the
  rounding cases. For each branch cap, run it with the root cap at its minimum and with
  a root cap several times larger.
- Run it with a budget large enough that no partial flush happens, and with a tiny
  budget that forces one every few edits.
- Vary how often it flushes: after every edit, every few edits, and rarely.
- Vary the merge threshold (0, half the leaf cap, the full leaf cap) and the small-hole
  cutoff (0, the leaf cap, several leaf caps).
- Keep forward shifts to a few leaf caps at most, so the model stays small. That range
  covers holes on both sides of the cutoff.

**Snapshot test.** During the model test, keep the snapshot from each flush with a copy
of the model beside it. At the end, every snapshot must pass `verify_at` and read back
exactly as its copy of the model, record by record.

**Block accounting test.** Wrap `MemoryBlockStore` in a test-only store that tracks live
keys and counts calls.

- Across every test, the count of `free` calls is zero.
- With no partial flush and no failure, after each flush every live block is reachable
  from some flushed root. Nothing extra was written.
- An edit with the budget not reached makes no `write` calls.
- Many edits to one leaf followed by a flush write one leaf and one branch per level.

**Memory test.** With 64-byte leaves, 8 entries per branch and a budget of 4096 bytes,
append a 1 MiB record, once in small writes and once in one large write. `memory_used`
must never exceed twice the budget. That bound is generous on purpose and should be
tightened once measured. After the flush, every leaf but the last must be full and the
record must read back correctly.

**Failure test.** A test-only store whose `write` or `read` fails after N calls, run for
every N in each scenario of section 8. Each time, the working tree must still read as
the model does, every snapshot must still read correctly, and a retried flush must
succeed. `BlockStoreError` only has `NotFound` today, so the test store returns
`NotFound` with a sentinel key. That avoids changing the block store for the sake of a
test. A real failure variant can come with the first backend that needs one.

**Targeted cases:**

- the worked example, built by hand with a branch cap of 4, a root cap of 4 and a leaf
  cap of 4096, for the start, end and position walks
- insert at the start, middle and end of a record, and into a full leaf
- repeated appends to one record, then a flush, checking every leaf but the last is full
- a record that spans several bottom branches, read across the boundary
- records with adjacent keys, checking that bytes never land in the neighbour
- one write far larger than a bottom branch can hold
- `read` of bytes that are pending, bytes that are stored, and a range covering both
- `replace` of equal length inside one leaf, and across two leaves and two bottom
  branches, with a longer and a shorter replacement
- `replace` of a whole record with nothing, checking the record is gone
- `write` giving the same contents as `replace` with length 0, and a backward shift the
  same as `replace` with no bytes
- backward shift that removes part of a leaf, whole leaves, whole branches, and the
  whole record
- a removal across many branches of a deep tree, checking the dropped branches were
  never read
- the three flush examples from section 5: the removal across branches (three blocks
  written, two trimmed leaves joined), the node carried up through two levels, and the
  pool between `MAX` and `2 * MIN`
- a backward shift that trims a full leaf to just above the merge threshold, checking
  after the flush that the neighbouring leaves keep their block keys
- a backward shift that trims a leaf to below the threshold, once with a neighbour it
  fits into and once without
- a forward shift at a leaf boundary, checking the flush writes no leaf and the gap
  reads as zeros
- a forward shift inside a leaf, shorter than the cutoff (stored as zero bytes) and
  longer (two leaves with a hole between)
- two forward shifts side by side, checking a single hole after the flush
- `write` into the middle of a hole, and `replace` over part of a hole
- a backward shift that removes part of a hole and all of a hole
- a forward shift of `1 << 40`, followed by small reads and writes around it
- a forward shift that would take the tree to 2^63 bytes, checking for `TooLarge`
- a leaf written by a partial flush and then edited again, checking the contents and
  that the early block is still in the store
- `discard` after edits, and after a partial flush, checking the tree reads as it did
  at the last flush
- tree growing and shrinking by a level
- a root split at exactly `ROOT_MAX + 1` entries, checking both halves reach `MIN`
- each rejected config
- each error: offset past the end, `replace` range past the end, backward shift larger
  than offset, read past the end

## 12. Build order

Each step ends with `cargo test`, `cargo clippy --all-targets -- -D warnings` and
`cargo fmt --check` passing.

1. **Scaffolding.** Module, types including the child reference type with its three
   forms, errors, config, node encode and decode with round-trip tests.
2. **Reading stored trees.** The block access type. The three walks, the snapshot
   readers and `verify_at`. Tested against hand-built trees: the worked example with the
   config given with it, and one tree containing holes.
3. **The working tree.** Loading on demand, inserting bytes, keeping sizes and keys
   correct, the two in-memory splits, `read` and `record_len` over pending changes, and
   `verify`. No flush yet: test against the model in memory only.
4. **Flush.** Leaf tidying, settling, the root rules, the write phase and publishing.
   This completes `write`. Start the model test, the snapshot test and the block
   accounting test here.
5. **Holes.** Forward `shift`, `write` into a hole, and the hole rules in tidying.
6. **Removal.** Removing a range in memory. This completes backward `shift` and
   `replace`, and exercises carrying up at the flush. Extend the model test.
7. **Memory pressure.** The budget, the partial flush, large writes in pieces and
   `discard`. Add the memory test and the tiny-budget runs of the model test.
8. **Failure test and tidy-up.** Update the Architecture section of `CLAUDE.md`.

## 13. Later: reclaiming space

Not part of this plan. Because nothing is freed, the store only grows. Reclaiming space
means deciding which versions are still wanted and freeing the blocks that only unwanted
versions use. Versions share blocks, so that needs one of:

- a count per block of how many kept versions refer to it, or
- a sweep that marks every block reachable from the kept roots and frees the rest. This
  also picks up blocks that a partial flush wrote and no flushed version ever used. The
  `BlockStore` cannot list its keys today, so a sweep would need something added there.

Nothing in this plan stands in the way of either.

## Assumptions to confirm

1. **`free` is called nowhere.** You asked for that. The cost is the blocks described
   in section 6: ones a partial flush wrote that were changed again or discarded before
   any flush used them. The alternative is to free exactly those, since no flushed
   version or snapshot ever referred to them. That keeps the store smaller under heavy
   memory pressure, at the price of the tree calling `free` after all.
2. **Reading past the end is an error**, not a short read. This catches mistakes in
   callers. The alternative is to return fewer bytes, as a file read does.
3. **Zero-length calls succeed and do nothing**: `write` with no bytes, `replace` that
   removes nothing and inserts nothing, `shift` by 0, `read` of length 0. The offset is
   still checked. A flush with nothing pending writes nothing.
4. **Caps are set in entries, not bytes**, for branches and the root. The defaults are
   102 for a branch, the most that fits in 4096 bytes, and 136 for the root.
5. **In branches above the bottom level, an entry's key is the highest key under that
   child**, and every child has one, including the last. Your answer covered the bottom
   level; this extends it upward in the same layout.
6. **The root cap has a floor.** A root cap below `2 * MIN` is rejected, because a root
   split could not then produce two legal branches. So the root block is always allowed
   to be larger than a branch block: 5444 bytes against 4084 at the defaults.
7. **Leaf packing** (section 5). Leaves are cut full-first, which keeps appended records
   fully packed. A dirty leaf is merged into an untouched neighbour only when it is
   below the merge threshold and the two fit in one. The threshold defaults to half the
   leaf cap. There is no guaranteed minimum leaf fill.
8. **A hole is marked by the top bit of the child size.** That keeps your entry layout
   at 40 bytes and leaves `BlockKey` fully opaque, at the price of limiting a tree to
   2^63 bytes. The alternatives are a reserved `BlockKey` value that no store may issue,
   which adds a rule to the block store, or an extra byte per entry, which lowers the
   branch cap from 102 to 99.
9. **Short holes inside a leaf are stored as zero bytes** (section 5). The cutoff
   defaults to the leaf cap. Setting it to 0 keeps every gap as a hole.
10. **`replace` removes forward from `offset`**, and its parameter order is
    `(key, offset, length, bytes)`.
11. **`total_len` and `record_len` are logical sizes** and include holes. There is no
    call that reports the bytes actually stored.
12. **Every edit is lazy.** There is no separate "in modification" mode to enter and
    leave: the tree is always in it, and `flush` is the only way to produce a version.
13. **Reads see pending changes, snapshots do not.** `snapshot()` and `root()` return
    the last flushed version even when changes are pending.
14. **Branches are only written early when they are legal on their own** (section 6),
    although you allowed a partial flush to write anything. The consequence is that the
    memory budget is a target and not a hard limit.
15. **The budget** counts leaf buffers and branch entries, defaults to 64 MiB, and a
    partial flush runs down to half of it.
16. **Extra methods** beyond the operations you listed: `record_len`, `total_len`,
    `verify`, `discard`, `has_pending`, `memory_used`, `snapshot` and the four `_at`
    readers.
17. **Types**: `offset` and `length` are `u64`, `amount` is `i64`, child sizes are `u64`
    with the top bit reserved.
18. **The tree owns its store** (`BTree<S: BlockStore>`), with `open` and `root` so a
    tree can later be reattached to a persistent store.
19. **Naming**: module `btree`, type `BTree`.
20. **Three walks per operation.** You said reaching offset n should be a simple tree
    walk using the child sizes. It is, once the record's start is known, but finding the
    start and the length takes two more walks of the same kind (section 3; one since
    note 16 of the Implementation notes). The
    alternative is to store more in each branch entry, such as the lowest key under the
    child, which changes your layout.

## Implementation notes

The assumptions above were implemented as written. Where the code goes beyond the plan or
differs from it:

1. **Appending to a dirty buffer** (section 4, inserting at a leaf's edge). New bytes also
   join a leaf that is already a dirty buffer, even at or above the leaf cap, since that
   costs no read. The plan only joined leaves below the cap. Without this, a run of
   appends left buffers of 1 to 2 leaf caps in the middle of a record. The flush settles
   each subtree's leaves separately, so those buffers were not always re-cut, and a
   non-full leaf could be left in the middle of an appended record. Now every buffer an
   append leaves behind is full except the last.
2. **The root's in-memory limit** is `max(2 * MAX, ROOT_MAX)` entries, not `2 * MAX`.
   `ROOT_MAX` may exceed `2 * MAX`, for example `MAX = 4` with a root cap of 12. A legal
   stored root would then break the limit as soon as an edit dirtied it.
3. **Only `write` is applied in pieces** (section 6). `replace` is one splice, so it is
   never left half applied (section 8). A `replace` with more bytes than the budget can
   therefore take memory over the budget until the next edit.
4. **A failed plan phase** (section 8). Settling takes a run's entries out into a pool. If
   a read fails mid-way, the pool goes back as dirty nodes of at most `2 * MAX` entries,
   and then any branch over the in-memory limit is split. The working tree keeps its
   contents and its relaxed limits, and a retried flush carries on.
5. **Settling at level 1** skips step 1 (settling each child's own entries), because
   tidying the joined pool of leaves covers it.
6. **The checkers do more than section 11 lists.** Both check that the lowest key under
   each child is no lower than the highest key under the child before it. Without
   that, a tree whose keys were out of order across two sibling branches passed both
   checkers, while a record in it could not be found. `verify` also checks that every
   clean node is identical to its block and that the cached memory counts are right.
7. **Test hooks.** Access to the store, dropping every clean node, and the memory
   high-water mark are `#[cfg(test)]` methods, so the public API is the one in section
   9.
8. **The memory bound is tightened** (section 11). The memory tests allow 1.6 times the
   budget rather than 2. The peaks measured, as multiples of the budget: 1.47 for one
   large write, 1.39 for removals scattered over a large record, 1.11 for small writes,
   1.10 for prepends and 1.01 for appends scattered over many records.
9. **An edit's start and end walks keep what they read** (sections 3 and 4). The
   branches they load stay in memory as clean nodes, as the edit's other loads do. That
   makes "editing the same place twice reads nothing the second time" hold, and a test
   checks it. `read` and the other read-only calls still keep nothing.
10. **Failure coverage beyond section 11.** Besides the every-N failure tests, the model
    test has a mode that makes the store fail part way through random edits and flushes,
    then checks the working tree and retries.
11. **Branches written early are written whole** (section 6, "What goes first", step 3).
    The plan wrote the first `MAX` entries of a branch over `MAX` and left the rest in
    memory. A branch of `MAX + 1` or `MAX + 2` entries then left 1 or 2 behind, below
    `MIN`, which could never be written early. Repeated prepends made one such branch
    on every write. Memory grew past the data written, and every edit rescanned the
    whole tree: 16,000 prepends took 30 seconds and 2 MB with a 4 KB budget. Now:
    - A branch is written as the fewest blocks of even size that each hold `MIN` to
      `MAX` entries.
    - A branch that cannot be split that way is pooled with its untouched neighbours,
      as a flush pools siblings, until the pool can be, and the pool is written. That
      covers a branch with fewer than `MIN` entries and one with more than `MAX` but
      fewer than `2 * MIN`. Two neighbours are always enough.
    - A neighbour that is only stored is read. So a partial flush can now fail on a
      read as well as a write, with the same result: the edit is not applied.
    - Only a branch with no untouched neighbour, or with children still in memory,
      stays in memory. This narrows the first limit in section 6: scattered removals
      no longer leave many small branches behind. The same 16,000 prepends take 30
      milliseconds.
12. **The in-memory split is even** (section 4, "Keeping nodes a workable size"). A
    branch over `2 * MAX` entries is spread evenly over the fewest branches that hold
    it, each with `MIN` to `MAX` entries, rather than having `MAX` at a time moved off
    its front. The plan's split left `MAX + 1` entries behind. That is too many for one
    block and too few for two, and after a prepend nothing touched them again. Every
    piece is now a legal block that a partial flush can write. The cost is that in a
    long append under memory pressure, the branches written early are about two-thirds
    full rather than full. Without memory pressure the flush still spreads them over
    the fewest nodes.
13. **A partial flush that cannot reach its target is not rerun at once** (section 6,
    "The budget"). It runs again only once memory has grown by a quarter of the budget
    past where the last one ended. Otherwise, while memory is stuck above the budget,
    every edit would scan the whole working tree for nothing. A partial flush that
    reaches its target, a full flush or a discard resets this.
14. **The small-hole cutoff must be at most the memory budget** (section 9). A flush
    holds the zero bytes of every hole it converts in memory. An unbounded cutoff let
    one terabyte hole become a terabyte allocation. Section 9 said no check covers the
    tuning settings, and this is now the one exception.
15. **Writes go to the store a level at a time** (section 5, the write phase, and
    section 6). Built with step 4 of `docs/service-throughput-plan.md`, which adds
    `BlockStore::write_many`. A flush writes every dirty leaf with one `write_many`,
    then the dirty branches of each level from the bottom up, one `write_many` a level.
    That is still children before parents, with the root last. A partial flush gathers
    every block it writes, leaves and then branches, and writes them together. A part
    of a branch that was not written stays in memory as a dirty branch, still a legal
    block, where before the rest of a branch whose write failed stayed as one unsettled
    branch. The failures in section 8 leave what they did: written nodes recorded as
    stored, the others dirty in memory.
16. **The start and end walks are one walk** (section 3), built with step 5 of
    `docs/client-api-plan.md`. It goes down one way while one child holds both ends,
    and both ways only below the branch where they part, so a record under one bottom
    branch costs one walk: `record_len` takes one walk and `read` two. An edit's walks
    keep what they read, as before (note 9); its end half is the append's walk to the
    end. The same step added a read cursor (`BTree::cursor`, `btree/cursor.rs`), which
    keeps the path to the last place read so a scan reads each branch and leaf once,
    and finds holes from the bottom-level entries without reading a leaf. That plan's
    Implementation notes ("Step 5, faster walks") describe both.
