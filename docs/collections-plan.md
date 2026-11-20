# Collections on records: design plan

This is a plan for a library of collection classes, each stored in one record of a
partition: fixed-width lists, sets and maps, and sets and maps of delimited strings.
A data model builds its tables and indexes from them. It is built, all seven steps:
see [Implementation notes](#implementation-notes).

The library is a client of the database. It is built on the public calls of
`db::magoi` and on nothing below them.

Decisions that came from you are marked **(decided)**. Points you accepted are marked
**(agreed)**, and name their assumption in
[Assumptions to confirm](#assumptions-to-confirm). Everything else is my choice.

**Status:** written on 20 November 2026, after a discussion of the design the same
day. Every assumption is answered: you accepted twelve of the thirteen as written,
and for the ninth chose to leave `compact` out, the same day. Points you accepted are
marked **(agreed)**. Built the same day, all seven steps, and not committed yet; a
second reader reviewed the build the same day, and what it found was fixed (the notes'
"After a review"). The text above the Implementation notes is
the plan as it was when the build began.

**Names.** A review of the names followed, the same day, and you chose its renames.
The plan uses the new names throughout; the discussion and your answers used the old
ones:

| Was | Now |
| --- | --- |
| `DelimitedSet` | `DelimitedList` |
| `KeyValueStringSet` | `StringStringMap` |
| `StringMap<K>` | `FixedKeyStringMap<K>` |
| `Vector<T>` | `FixedList<T>` |
| the `Reader` trait | `Snapshot` |
| the `Fixed` trait | `FixedWidth` |
| `Error::Db` | `Error::Magoi` |
| `set` on the three maps | `insert` |
| `AppendLog::push` | `AppendLog::append` |
| `read_at` on the delimited core | `get_at` |
| `Search`, for both cores | `Search` for `FixedList`, `EntrySearch` for `DelimitedList` |

The wrappers' `iter_from` now takes a string or a key, not an offset (section 8).

Four smaller points of the same review, which you also chose:

- `upper_bound_by` returns the index or offset alone (sections 5 and 7).
- Every class but `Sequence` has `is_empty` (section 4).
- `iter` takes no range; `range` is the bounded form (sections 5 and 6).
- The two string maps' `insert` returns the old value, as `SortedMap`'s does
  (section 8).

Assumption 11 no longer calls `index_of` a Rust name.

Seven things are easy to miss:

- **No call reads a whole record.** `Tx::get` and `View::get` do, so the library never
  calls them. Every read goes through a `Record` handle, by seek and read (section 4).
- **An empty collection is a missing record.** A record with no bytes does not exist,
  and no class has a header, so there is nothing to tell "empty" from "never made".
- **Nothing is stored about a collection but its elements.** The element type, the
  collation and the entry limit live in the code that opens it. Opening a record with
  another type or another collation is not detected: searches give wrong answers and
  inserts break the order (section 12).
- **An index or offset is good until the next edit of that collection.** `search_by`
  returns a place, and `insert_at` trusts it.
- **The entry limit bounds a search only if every insert kept it.** It is checked on
  insert and not stored. A probe reads the whole entry it lands in, however long that
  entry is (section 7).
- **A search by string in a composed index is a search inside a search** (section 10).
- **The cost claims are checked by counting probes and bytes read, not block reads**
  (section 11).

## 1. Terms

| Term | Meaning |
| --- | --- |
| **Collection** | One record read as a sequence of elements, through one of the classes here. |
| **Descriptor** | A small value that names a collection: its record key and what is needed to read it (the element type, a collation, a limit). It holds no transaction and no data. |
| **Snapshot** | A transaction or a view: anything a collection can be read from. A transaction's includes its own edits so far. |
| **Slot** | One element of a fixed-width collection, `WIDTH` bytes. |
| **Entry** | One element of a delimited collection: bytes that hold no `0xFF`, followed by one `0xFF`. |
| **Probe** | One step of a binary search: a seek, a read, and one call of the comparator. |
| **Core** | `FixedList` and `DelimitedList`: the two classes that read and edit records. Every other class is a *wrapper* that holds a core and adds an order or an entry format. |

## 2. What was decided

- **No call takes time that grows with the collection's length.** **(decided)**
  Inserting and deleting bytes inside a record is a walk of the tree, not a move of
  the bytes after them, which is what makes sorted collections in one record
  practical. Iteration costs what it returns.
- **The library has no concurrency logic.** **(decided)** A transaction works on its
  snapshot and sees nobody else's edits. What happens to two transactions that edit
  the same collection is the partition's type's business at commit: under `records`
  the second gets `Conflict`, and `transact` runs it again.
- **Several collections are usable at once in one transaction.** **(decided)** A data
  model's structures span several collection records.
- **A list keeps duplicates. A set refuses them.** **(decided)**
- **The caller supplies every record key.** **(decided)** The library never allocates
  or derives one. How keys are laid out, numbered or hashed is the data model's.
- **No headers.** **(decided)** A record holds elements and nothing else: no count, no
  type tag, no collation tag.
- **Strings are stored delimited, with a limit on entry length set in the
  descriptor.** **(decided)** They have no count and no access by position.
- **Positional access to strings is composed, not built in.** **(decided)** A
  fixed-width list of row ids, ordered by the strings they refer to, over a map from
  row id to string (section 10).
- **The map from row id to string is one record.** **(decided)** Its key is encoded so
  that the scan for a delimiter can never stop inside it (section 8).
- **`DelimitedList` is the class the string collections are built from.** **(decided)**

## 3. The classes

Each is one record.

| Class | Built on | Order | Calls |
| --- | --- | --- | --- |
| `FixedList<T>` | core | as inserted | `len`, `is_empty`, `get`, `set`, `insert_at`, `remove_at`, `push`, `iter`, `range`, `search_by`, `upper_bound_by` |
| `SortedList<T>` | `FixedList<T>` | `T`'s, duplicates kept | `insert`, `remove`, `contains`, `index_of`, `len`, `is_empty`, `get`, `iter`, `range` |
| `SortedSet<T>` | `FixedList<T>` | `T`'s, duplicates refused | as `SortedList`; `insert` says whether it added |
| `SortedMap<K, V>` | `FixedList<(K, V)>` | by `K`, one slot a key | `insert`, `get`, `remove`, `len`, `is_empty`, `get_at`, `iter`, `range` |
| `Queue<T>` | `FixedList<T>` | arrival | `push`, `pop`, `peek`, `len`, `is_empty` |
| `AppendLog<T>` | `FixedList<T>` | arrival | `append`, `get`, `len`, `is_empty`, `iter`, `range` |
| `Sequence` | none | none | `next`, `current` |
| `DelimitedList` | core | the caller's comparator | `search_by`, `upper_bound_by`, `get_at`, `insert_at`, `remove_at`, `replace_at`, `iter_from`, `is_empty` |
| `CollatedStringSet` | `DelimitedList` | a collation, duplicates refused | `insert`, `remove`, `contains`, `is_empty`, `iter`, `iter_from` |
| `CollatedStringList` | `DelimitedList` | a collation, duplicates kept | as the set |
| `StringStringMap` | `DelimitedList` | by key, in byte order | `insert`, `get`, `remove`, `is_empty`, `iter`, `iter_from` |
| `FixedKeyStringMap<K>` | `DelimitedList` | by `K` | `insert`, `get`, `remove`, `is_empty`, `iter`, `iter_from` |

`SortedList`, `DelimitedList` and the last four came from the discussion, three of them
under the old names the Status lists. `FixedList` is
my proposal, and is the core the fixed-width classes need. `SortedSet`, `SortedMap`,
`Queue`, `AppendLog` and `Sequence` are my proposals too. All are built **(agreed)**
(assumption 2).

## 4. The shape of a call

### Descriptors

A collection is opened by making a descriptor, which costs nothing:

```rust
let ages: SortedList<u32> = SortedList::at(ages_key);
let names = CollatedStringSet::at(names_key, Bytewise).max_entry_len(256);
```

- A descriptor is `Copy` when what it holds is (a key, a zero-sized collation, a
  number). It can be a field of the data model's own structs, and it is still valid
  in the next run of a `transact` closure.
- Every call takes the transaction or view it works on. Nothing is borrowed between
  calls, so any number of collections are used in one transaction. **(decided)** for
  the property; the descriptor as the way of getting it is **(agreed)** (assumption
  1).

### Reading from a transaction or a view

Reads work on both. `magoi` has no trait over the two, so this plan adds one, the
only change to `magoi` **(agreed)** (assumption 3):

```rust
/// In `db::magoi`. Implemented by `Tx<C>` and `View<C>`.
pub trait Snapshot {
    type Connector: Connector;
    fn record(&self, key: RecordKey) -> Result<Record<'_, Self::Connector>, Error>;
}
```

The signatures, shown on `FixedList`. The other classes follow them:

```rust
impl<T: FixedWidth> FixedList<T> {
    pub const fn at(key: RecordKey) -> Self;

    pub fn len<S: Snapshot>(&self, s: &S) -> Result<u64, Error>;
    pub fn get<S: Snapshot>(&self, s: &S, index: u64) -> Result<Option<T>, Error>;
    pub fn search_by<S: Snapshot>(
        &self,
        s: &S,
        cmp: impl FnMut(&T) -> Result<Ordering, Error>,
    ) -> Result<Search, Error>;

    pub fn insert_at<C: Connector>(
        &self,
        tx: &mut Tx<C>,
        index: u64,
        value: &T,
    ) -> Result<(), Error>;
}
```

- **Every call is generic over the connector.** A bare `Tx` means
  `Tx<LocalConnector>`, and the tests run on `SimConnector`.
- **A comparator is given only to calls that read.** Those take `&S`, so the
  comparator can capture the same snapshot and read other records through it. No call
  takes both `&mut Tx` and a comparator: an insert in a caller's order is a
  `search_by` and then an `insert_at`. The wrappers with a natural order (`insert`,
  `remove`, `contains`) need no comparator from the caller.
- **`cmp(element)` returns how the element compares with what is searched for**, as
  for `binary_search_by` in the standard library. It may fail, since it may read.
- **Every class but `Sequence` has `is_empty`.** It opens the record and tests its
  length, so it is one walk of the tree.
- **Edits go through `Tx`'s own calls** (`insert`, `delete`, `append`, and a
  `RecordMut` to overwrite), so in a `records` partition the transaction notes the
  record as it does for any edit. System keys are refused there, as for any edit.

### How a call reads

1. Open a `Record` handle on the key. That is one walk of the tree, and it gives the
   record's length.
2. Seek and read through the handle. It reads through a cursor, so probes near one
   another share the branches already read.
3. Drop the handle. An edit then goes through the transaction.

A call never asks for bytes past the length it was given, and checks the length
before it reads, so a short or misaligned record is reported as `Malformed` and never
as an unexpected end of file from `read_exact`.

## 5. The fixed-width core: `FixedList<T>`

A record of `len / WIDTH` slots, back to back.

### Element types

```rust
pub trait FixedWidth: Sized {
    const WIDTH: usize;
    fn encode(&self, out: &mut [u8]);
    fn decode(bytes: &[u8]) -> Self;
}
```

| Type | Stored as |
| --- | --- |
| `u8` to `u128` | big-endian |
| `i8` to `i128` | big-endian, with the sign bit flipped |
| `[u8; N]` | as it is |
| `RecordKey` | its `u128` |
| `(A, B)` | `A`, then `B` |

Byte order is value order for every one of them, so a model can also compare slots
as bytes. The library itself decodes and compares with `Ord`. **(agreed)**
(assumption 5.)

A record whose length is not a multiple of `WIDTH` is `Malformed`.

### The search

`search_by` finds the first slot that does not compare `Less` (a lower bound), and
`upper_bound_by` the first that compares `Greater`. Both are a binary search over the
indexes `0..len`:

- at most `ceil(log2(len + 1))` probes, each one slot read at its offset;
- once the range left is 4,096 bytes or less, it is read once and finished in memory.

`search_by` returns `Search::Found(index)` when that slot compares `Equal`, and
`Search::Missing(index)`, where the element belongs, otherwise. With duplicates,
`Found` is the first of them. `Search::index()` gives the index either way.
`upper_bound_by` returns the index alone, which is `len` when no slot compares
`Greater`.

The comparator must agree with the order the slots are in. Nothing checks that.

### Edits

| Call | Edit |
| --- | --- |
| `insert_at(tx, i, v)` | one insert of `WIDTH` bytes at `i * WIDTH`; `i` may be `len` |
| `remove_at(tx, i)` | one delete of `WIDTH` bytes |
| `set(tx, i, v)` | one overwrite of the slot |
| `push(tx, v)` | one insert at the end |

An index past the end is `OutOfRange`. `get` past the end is `None`.

`iter(s)` yields `Result<T, Error>` for every slot, and `range(s, a..b)` for a range
of indexes, reading forward in pieces of up to 4,096 bytes. Each borrows the
snapshot, so the collection cannot be edited under it.

## 6. The fixed-width wrappers

- **`SortedList<T: FixedWidth + Ord>`.** `insert` puts a value after any equal ones (an
  upper bound, so equal values stay in the order they came). `remove` takes out the
  first equal one and says whether there was one. `index_of` is the first equal one.
  `contains`, and `FixedList`'s `len`, `is_empty`, `get`, `iter` and `range` (by
  index). It has no call that takes a
  comparator or a position to edit at: a list kept in an order other than `T`'s own
  is a `FixedList`, on which these calls would give wrong answers (section 10).
- **`SortedSet<T: FixedWidth + Ord>`.** The same, but `insert` adds nothing when an equal
  value is there, and returns whether it added.
- **`SortedMap<K, V>`.** Slots of `K` then `V`, ordered by `K`, one slot a key. `insert`
  overwrites the value of a key that is there, and returns the old one. `get`,
  `remove`, `len`, `is_empty`, `get_at(i)` for the pair at a position, `iter` over
  every pair, and `range` over a range of keys.
- **`Queue<T>`.** `push` at the end, `pop` and `peek` at the front. `pop` on an empty
  queue is `None`.
- **`AppendLog<T>`.** `append` is an explicit append (`Tx::append`), so in a `records`
  partition appends by two clients merge, and so the tree stores each commit's appends
  as leaves of their own. `FixedList::push` is an ordinary insert at the end, which
  joins a short last leaf and conflicts with other clients'. **(agreed)** (assumption
  9.) The class has no `compact`: packing those leaves costs more the more of the
  record small appends built up, which the rule of section 2 forbids. A model that
  wants it calls `Tx::compact` on the record's key. **(decided)**
- **`Sequence`.** A record of 8 bytes. `next` reads the number, adds 1, stores it and
  returns it, so the first is 1; a missing record counts as 0. `current` reads it. At
  `u64::MAX` it fails `Overflow`. You noted that a model could build a sequencer from
  the other classes; you chose to have this one as well. **(agreed)** (assumption 2.)

## 7. The delimited core: `DelimitedList`

A record of entries. Each entry is bytes that hold no `0xFF`, then one `0xFF`. The
entries are in an order the caller's comparator defines. The core does not know what
an entry means, and does not refuse duplicates: a wrapper does.

```rust
let set = DelimitedList::at(key).max_entry_len(1024);
```

### The entry limit **(decided)**

`max_entry_len` counts an entry's bytes without its `0xFF`. The default is 1,024
**(agreed)** (assumption 7).

- `insert_at` and `replace_at` refuse a longer entry (`EntryTooLong`), and one that
  holds `0xFF` (`ReservedByte`).
- Nothing else uses it. It is not stored, and a search never depends on it, so a model
  may change it at any time. An entry put in under a larger limit stays readable.

### The search

`search_by(s, cmp)` finds the first entry that does not compare `Less`. Each turn
lands on a byte, finds the whole entry that byte is in by scanning back and forward
for `0xFF`, and compares that entry:

```text
if the record's last byte is not 0xFF: Malformed
lo = 0, hi = the record's length
while lo < hi
    mid = lo + (hi - lo) / 2
    a = one past the last 0xFF in lo..mid, or lo if there is none
    b = the first 0xFF at or after mid
    if cmp(the bytes a..b) is Less
        lo = b + 1
    else
        hi = a
the answer is lo
```

`upper_bound_by` finds the first entry that compares `Greater`: the same loop, with
"is not `Greater`" where this says "is `Less`". It returns the offset
alone, which is the record's length when no entry compares `Greater`.

- **What stays true.** `lo` and `hi` are each an entry's start or the record's end,
  so `lo..hi` is a whole number of entries and its last byte is `0xFF`. Every entry
  before `lo` compares `Less`, and no entry from `hi` on does.
- **`b` is always found before `hi`**, because the byte before `hi` is `0xFF`. When
  the byte at `mid` is itself `0xFF`, the entry is the one it ends, and `b = mid`.
- **Why it ends, and how soon.** The entry compared holds `mid`, and it leaves the
  range whichever way the comparison goes: what is left is all before it or all after
  it. So each turn at least halves the range, and there are at most
  `floor(log2(the record's length)) + 1` turns.
- **The result.** `EntrySearch::Found { offset, entry }` if the entry at `lo` compared
  `Equal`, and `EntrySearch::Missing { offset }` otherwise. It needs no further read: when
  `lo` and `hi` meet below the record's end, the entry there is the last one that set
  `hi`, and its comparison is kept. `EntrySearch` is
  a type of its own, apart from `FixedList`'s `Search`: its place is a byte offset,
  which `offset()` gives either way.
- **A record that does not end in `0xFF`** is `Malformed`, found by reading its last
  byte before the loop.

**Cost.** Each turn reads the entry it lands in and no other, in pieces of 256 bytes
back from `mid` and forward from it. So a turn reads no more than the longest entry
in the record and two pieces, and that is within the limit only if every insert was
made under it.

### Edits and reads by offset

| Call | What it does |
| --- | --- |
| `get_at(s, offset)` | the entry that starts at `offset`, without its `0xFF` |
| `insert_at(tx, offset, entry)` | one insert of the entry and its `0xFF` |
| `remove_at(tx, offset)` | one delete of the entry and its `0xFF` |
| `replace_at(tx, offset, entry)` | a delete and an insert |
| `iter_from(s, offset)` | each entry from `offset` on, with its offset |

Each checks that `offset` is an entry's start: 0, or the byte before it is `0xFF`
(one read). Otherwise it fails `NotAnEntry`. `insert_at` also takes the record's
length, to add at the end.

## 8. The delimited wrappers

All four keep strings, which are UTF-8, and UTF-8 never holds `0xFE` or `0xFF`. So
no entry needs escaping. An entry that is not UTF-8 when read back is `Malformed`.

| Class | Entry | Compared by |
| --- | --- | --- |
| `CollatedStringSet<L>` | `string` | the collation `L`, on the whole string |
| `CollatedStringList<L>` | `string` | the same |
| `StringStringMap` | `key 0xFE value` | the key, in byte order |
| `FixedKeyStringMap<K>` | `K` in 7-bit bytes, then the value | the key's bytes |

- **A collation** is a comparison of two strings:

  ```rust
  pub trait Collation {
      fn compare(&self, a: &str, b: &str) -> Ordering;
  }
  ```

  It is implemented for any `Fn(&str, &str) -> Ordering`, and the library gives
  `Bytewise` and `AsciiCaseInsensitive`. The same one must be given every time the
  collection is opened. **(agreed)** (assumption 6.)
- **A duplicate in a set is a string the collation calls `Equal`.** Under
  `AsciiCaseInsensitive`, "a" and "A" are one element, and the first one inserted
  stays. In a list, an equal string goes after the ones there. `remove` takes out the
  first equal one. **(agreed)** (assumption 6.)
- **`StringStringMap`**: `insert(tx, key, value)` adds the entry, or replaces the
  value of a key that is there and returns the old one, as `FixedKeyStringMap`'s
  `insert` and `SortedMap`'s do. `get(s, key)`, `remove(tx, key)`. The key is found by
  cutting each entry at its first `0xFE`; an entry with none is `Malformed`. Keys are
  ordered as bytes **(agreed)** (assumption 8). The limit is on the whole entry, key
  and value.
- **`FixedKeyStringMap<K>`**. **(decided)** as a class; the encoding is **(agreed)**
  (assumption 4).
  The key is written seven bits to a byte, most significant first, so every byte is
  below `0x80`, the key has a fixed width, and byte order is numeric order:

  | Key | Bytes |
  | --- | ---: |
  | `u32` | 5 |
  | `u64` | 10 |
  | `u128`, `RecordKey` | 19 |

  A scan for `0xFF` therefore never stops inside a key. An entry shorter than its
  key, or with a key byte of `0x80` or more, is `Malformed`. The other way discussed,
  padding entries to cells and testing one byte of each cell, costs about 9 bytes an
  entry for a `u64` key where this costs 3, and needs a second layout.
- **`iter_from(s, from)` takes a string or a key, not an offset.** It starts at the
  first entry that does not compare `Less` than `from`: a string for the two collated
  classes, a key for the two maps. Offsets stay in `DelimitedList`.
- **A large value** does not go in one of these. The model stores it in a record of
  its own and keeps that record's key here.

## 9. Errors

```rust
pub enum Error {
    /// Anything the client API reported.
    Magoi(magoi::Error),
    /// The record is not what this class stores.
    Malformed { key: RecordKey, why: &'static str },
    EntryTooLong { len: usize, limit: usize },
    /// An entry given to a `DelimitedList` holds `0xFF`.
    ReservedByte,
    OutOfRange { index: u64, len: u64 },
    /// An offset given to a `DelimitedList` is not the start of an entry.
    NotAnEntry { offset: u64 },
    /// A `Sequence` at its last number.
    Overflow,
}
```

`From<magoi::Error>` is implemented, which is what `Partition::transact` asks of a
closure's error, and `From<io::Error>` through it, for the handle's reads. A
rejection or a commit in doubt comes back from `transact` as `Error::Magoi`.
**(agreed)** (assumption 10.)

## 10. Building on them

The composition decided for positional access to strings: a `FixedKeyStringMap` of the rows,
and a `FixedList` of row ids kept in the order of the rows' strings. It is a `FixedList`
and not a `SortedList`, because the order is the model's and not the ids' own.

```rust
let rows: FixedKeyStringMap<u64> = FixedKeyStringMap::at(rows_key);
let by_name: FixedList<u64> = FixedList::at(index_key);

db1.transact(|tx| {
    rows.insert(tx, 8, "bee")?;
    let place = by_name.search_by(&*tx, |&id| {
        let name = rows.get(&*tx, id)?.expect("an indexed row exists");
        Ok(name.as_str().cmp("bee").then(id.cmp(&8)))
    })?;
    by_name.insert_at(tx, place.index(), &8)?;
    Ok::<_, Error>(())
})?;
```

- **The comparator ends with the id.** Two rows can hold the same string. Ordering by
  string and then id makes every slot's place unique, so removing row 8 from the index
  is one search. With the string alone, it would be a walk along the equal ones.
- **`by_name` gives `len` and `get(i)`** in the strings' order, because its slots are
  8 bytes each. A row's position is what `search_by` returns for it.
- **The order of the edits matters.** The comparator reads `rows` for every id it
  probes, the one searched for included. So a row is put in the map before its id
  goes in the index, and its id is taken out of the index while the row is still in
  the map. To change a row's string: take the id out, change the string, put the id
  back.
- **The cost of a search by string.** The outer search makes about `log2(rows)`
  probes. Each calls `rows.get`, which opens the map's record (one walk) and makes
  about `log2(the map's bytes)` probes of its own. That is inherent in the
  composition.
- **Nothing ties the two records together.** The model edits both in one transaction,
  and the library does not know they are related.

Build step 1 compiles this example against stub signatures before anything else is
written, since the borrow of `tx` by the comparator is what the call shapes of
section 4 rest on.

## 11. Tests

The tests run on a `SimCluster`, as the client API's do, with leaves of 16 bytes and
branches of 4 entries (the caps `magoi/tests/support.rs` uses), so that every
collection of more than a few elements spans several leaves and levels.

- **Layout.** `src/collections/tests.rs` holds the `mod` lines; `tests/support.rs` the
  helpers; a file for each topic. The cluster, settings and partition helpers that
  `magoi/tests/support.rs` has move to `src/test_support.rs`, since two modules now
  use them.
- **A model test for each class**, against a standard collection (`Vec`, `BTreeSet`,
  `BTreeMap`, `VecDeque`): random calls from a seed, the whole collection compared
  after each, and again after the commit through a view of the new head. Several
  transactions a run, so most reads start from stored leaves.
- **The cost rule.** A counter in the library's one read helper, compiled only for
  tests, counts probes and bytes read through the handle:
  - a fixed-width search of `n` slots makes at most `ceil(log2(n + 1))` calls of the
    comparator and reads at most that many slots plus 4,096 bytes;
  - a delimited search of a record of `b` bytes makes at most `floor(log2(b)) + 1`
    calls and reads, each turn, no more than the entry it compares and two pieces;
  - `insert`, `remove`, `get` and `len` read no more than their search does.

  This does not count blocks read from the store: `Tx` exposes no such count. So the
  tests show that no call reads the record through; that each read is a walk and not
  more rests on the tree and its own tests.
- **Targeted cases.**
  - `Malformed`: a fixed-width record with a length off by one; a delimited record
    with no final `0xFF`; an entry that is not UTF-8; a key/value entry with no
    `0xFE`; a `FixedKeyStringMap` entry shorter than its key. Each made with `Tx::put`.
  - The limit: an entry at it, one over it, an entry put in under a larger limit
    found and read under a smaller one.
  - `ReservedByte`, `NotAnEntry` (an offset inside an entry), `OutOfRange`.
  - Duplicates: a list keeps them in arrival order; a set refuses them; a set under
    `AsciiCaseInsensitive` keeps the first of "a" and "A".
  - Empty: every class on a missing record; the record gone after the last element
    is removed.
  - The delimited search with one entry, with entries of one byte, with the empty
    string as an entry, with `mid` on a `0xFF`, and with an entry longer than a piece.
  - Encodings: each `FixedWidth` type and each 7-bit width at its lowest, highest and
    middle values, and that byte order is value order.
- **Together.**
  - Several collections edited in turn in one transaction.
  - The composed index of section 10 against a model, with rows that share a string.
  - A batch: one transaction that makes a few thousand edits across several
    collections, compared with the models after the commit. You expect clients to
    batch what they can into one commit, not to commit many small changes. The step
    reports how long the batch took and the counter's probes and bytes, which show
    whether opening a record for each call is worth acting on (section 15). Its size
    is set so that the test takes about a second, and the report gives the number.
  - In a `records` partition: two transactions on one collection, the second
    `Conflict`; on two collections, both merged; two `AppendLog` appends merged, in
    commit order; a `transact` closure run twice gives the same result as once.
  - A view at an old head reads the collection as it was.
- **Checking the tests.** Mutations of the build, one at a time, as the other plans
  did: the search's bounds off by one, the scan back stopping a byte late, the
  terminator not written, a lower bound where the list wants an upper one. Each must
  fail a test.

The suite takes 25 to 28 s today. Each step reports what it added.

## 12. What the library does not do

- **It does not check that a collection is opened as what it is.** The model must use
  the same element type, collation and key for a record every time.
- **It does not check the order.** A comparator that disagrees with the stored order,
  or an `insert_at` at the wrong place, leaves a collection whose searches are wrong.
- **It does not allocate keys**, nor tie one record to another.
- **It has no count or access by position for strings**, and no `iter` backwards.
- **It does not stop two transactions conflicting.** Collections that different
  clients change often belong in different records.
- **It stores no bytes that are not UTF-8** in the string classes. `DelimitedList`
  itself takes any bytes without `0xFF`.

## 13. Files

| File | What |
| --- | --- |
| `src/magoi.rs`, `magoi/tx.rs`, `magoi/view.rs` | the `Snapshot` trait and its two implementations |
| new `src/collections.rs` | the module's documentation and its `pub use` lines |
| new `src/collections/error.rs` | `Error` |
| new `src/collections/codec.rs` | `FixedWidth`, the 7-bit keys, and the one read helper |
| new `src/collections/fixed_list.rs` | `FixedList`, `Search`, the iterator |
| new `src/collections/sorted.rs` | `SortedList`, `SortedSet`, `SortedMap` |
| new `src/collections/queue.rs` | `Queue`, `AppendLog`, `Sequence` |
| new `src/collections/delimited.rs` | `DelimitedList`, `EntrySearch` |
| new `src/collections/strings.rs` | `Collation`, `CollatedStringSet`, `CollatedStringList`, `StringStringMap`, `FixedKeyStringMap` |
| new `src/collections/tests.rs`, `tests/` | section 11 |
| `src/lib.rs` | `pub mod collections;` |
| `src/test_support.rs`, `src/magoi/tests/support.rs` | the helpers that move |

No wire message is added, no file format changes, and nothing below `magoi` is
touched.

## 14. Build order

Each step ends with `cargo test`, `cargo clippy --all-targets -- -D warnings` and
`cargo fmt --check` passing, and with a report. Step 1 is a gate.

1. **The call shapes.** The `Snapshot` trait in `magoi`, with `introduction.md` section
   4 updated in the same step. The module with `Error`, the traits, and every class's
   signatures with bodies that are not written (`todo!()`). The example of section 10
   as a test that only has to compile. **Gate:** the report shows the signatures as
   built. If the example needs another shape than section 4 gives, stop and say which.
2. **The fixed-width core.** `FixedWidth` and its types, the read helper and its counter,
   `FixedList`, its model test, the cost tests and its targeted cases.
3. **The fixed-width wrappers.** `SortedList`, `SortedSet`, `SortedMap`, `Queue`,
   `AppendLog`, `Sequence`, each with its model test.
4. **The delimited core.** `DelimitedList`, its model test against a sorted `Vec` of
   byte strings, the cost tests, the limit and the malformed cases.
5. **The delimited wrappers.** `Collation` and the two given, the four classes, the
   7-bit keys, each class's model test.
6. **Together.** The tests of section 11's "Together", and the mutations. The report
   gives the batch test's numbers.
7. **Tidy-up.**
   - A new `docs/client/collections.md` in the client guide: the classes, the two
     layouts, the rules of section 12, and the composed index. Every snippet compiled
     and run on a `Magoi::local` system, as `CLAUDE.md`'s "Checking it" says.
   - `CLAUDE.md`: the library under "Two kinds of work" and the Architecture index, a
     row for it in "Keeping it current", and "Plans not built yet".
   - A new `.claude/rules/collections.md`, with `paths` for `src/collections.rs` and
     `src/collections/**`, and the `Snapshot` trait in `.claude/rules/magoi.md`.
   - `docs/handoff.md`, section 12.

## 15. Later

Not part of this plan. The first two are for batches, and the batch test of section
11 gives the numbers to decide them on:

- **A handle that stays open over several calls** on one collection, keeping its
  cursor, if opening a record for each call shows up in measurements.
- **Loading many sorted elements at once**, as one insert.
- **`Tx::replace`**, so that `replace_at` is one edit and not two.
- **Values that are not strings** in the delimited classes, which need escaping.
- **Floating-point elements**, which need an order chosen for them.
- **Iterating backwards** over a delimited collection.
- **A scenario in the load tool** that measures these calls on a real cluster.

## Assumptions to confirm

**Your answers.** On 20 November 2026 you accepted twelve as written. Where one
offered a choice, that is the choice I proposed: a descriptor (1), all five classes
built (2), the `Snapshot` trait added to `magoi` (3), the 7-bit key (4), a set's
duplicate being what the collation calls `Equal` (6), and Rust's names (11). The
ninth you changed: `AppendLog` has no `compact`. Each point is marked **(agreed)**
where the plan states it.

The first four change the build most.

1. **A collection is a descriptor, and every call takes the transaction or view**
   (section 4). You decided that several collections must be usable at once; this is
   how. The other way is a handle that holds the transaction, as in your first
   example (`slist = sortedInt32List(tx, key)`), which needs `Tx` to allow edits
   through a shared reference.
2. **`SortedSet`, `SortedMap`, `Queue`, `AppendLog` and `Sequence` are built**
   (section 6). They are my proposals. Each is small, and any can be dropped;
   `Sequence` most readily, since a model can build its own. `FixedList` is also mine,
   and stays whatever is dropped: `SortedList` is built on it.
3. **One public addition to `magoi`: the `Snapshot` trait**, implemented by `Tx` and
   `View` (section 4). Without it every read call exists twice.
4. **`FixedKeyStringMap`'s key is stored seven bits to a byte** (section 8), not in padded
   cells. Its key types are `u32`, `u64`, `u128` and `RecordKey`.
5. **Fixed-width elements are big-endian, signed ones with the sign bit flipped**, so
   that byte order is value order (section 5). The types of the table there are the
   ones built first.
6. **A collation is a comparison function**, with `Bytewise` and
   `AsciiCaseInsensitive` given. A set's duplicate is a string the collation calls
   `Equal`; a list puts an equal string after the ones there; `remove` takes the
   first equal one (section 8).
7. **The entry limit defaults to 1,024 bytes**, counts the whole entry without its
   `0xFF`, and is checked on insert only (section 7).
8. **`StringStringMap` orders keys as bytes**, with no collation.
9. **`FixedList::push` is an ordinary insert and `AppendLog::append` an explicit append**
   (section 6). That is the only difference between the two classes. As written,
   `AppendLog` also had `compact`, whose cost grows with the part of the record it
   rewrites, an exception to the rule of section 2. You chose the other way: it is
   left out, and a model that wants it calls `Tx::compact` on the record's key
   itself.
10. **The library has an error type of its own**, `collections::Error`, which wraps
    `magoi::Error` (section 9), and `magoi::Error` gets no new variant.
11. **The names follow Rust's**: `len`, `is_empty`, `contains`, where your examples had
    `size`. `index_of` is your `indexOf` in Rust's case; Rust has no name of its own
    for it. Since the review, a map's write is `insert` and the bounded `iter` is
    `range`, as `BTreeMap`'s are.
12. **The module is `db::collections`**, in this package, using only `magoi`'s public
    calls (section 13).
13. **The client guide gets a file for it** in the tidy-up, `docs/client/collections.md`
    (section 14).

## Implementation notes

Built on 20 November 2026, every step in order. Steps 1 to 5 each ended with the
collections' own tests passing (`cargo test --lib collections`); clippy was first run
clean after step 5 (with the step-1 `allow` on unwritten bodies removed), and fmt and
the whole suite after step 6. At the end, after the review below, all of it passes:
474 unit tests and 3 doc tests (437 and 3 before), in 26.3 s on the development PC (25
to 28 s before); the 37 collections tests take about 2 s together.

### Step 1: the gate

**It passed.** The example of section 10, pasted as written into a function generic
over `C: Connector` (`collections/tests/shapes.rs`, `composed_index`), compiled against
the signatures of section 4 with `todo!()` bodies, unchanged. The comparator's shared
borrow of the transaction (`&*tx`) beside the search's own is what it rested on, and
it needed nothing else. The function is also run for real in step 6
(`together::the_plan_example_runs`).

The signatures as built, on `FixedList` (the other classes follow them):

```rust
pub trait Snapshot {                                   // in db::magoi
    type Connector: Connector;
    fn record(&self, key: RecordKey) -> Result<Record<'_, Self::Connector>, Error>;
}

impl<T> FixedList<T> {
    pub const fn at(key: RecordKey) -> Self;
    pub const fn key(&self) -> RecordKey;
}
impl<T: FixedWidth> FixedList<T> {
    pub fn len<S: Snapshot>(&self, s: &S) -> Result<u64, Error>;
    pub fn is_empty<S: Snapshot>(&self, s: &S) -> Result<bool, Error>;
    pub fn get<S: Snapshot>(&self, s: &S, index: u64) -> Result<Option<T>, Error>;
    pub fn iter<'s, S: Snapshot>(&self, s: &'s S)
        -> Result<FixedIter<'s, T, S::Connector>, Error>;
    pub fn range<'s, S: Snapshot>(&self, s: &'s S, range: impl RangeBounds<u64>)
        -> Result<FixedIter<'s, T, S::Connector>, Error>;
    pub fn search_by<S: Snapshot>(&self, s: &S,
        cmp: impl FnMut(&T) -> Result<Ordering, Error>) -> Result<Search, Error>;
    pub fn upper_bound_by<S: Snapshot>(&self, s: &S,
        cmp: impl FnMut(&T) -> Result<Ordering, Error>) -> Result<u64, Error>;
    pub fn set<C: Connector>(&self, tx: &mut Tx<C>, index: u64, value: &T)
        -> Result<(), Error>;
    pub fn insert_at<C: Connector>(&self, tx: &mut Tx<C>, index: u64, value: &T)
        -> Result<(), Error>;
    pub fn remove_at<C: Connector>(&self, tx: &mut Tx<C>, index: u64) -> Result<T, Error>;
    pub fn push<C: Connector>(&self, tx: &mut Tx<C>, value: &T) -> Result<(), Error>;
}
```

`introduction.md` section 4 got a subsection on `Snapshot`, with a snippet run on
`Magoi::local` in step 7.

### Where the build fills in what the plan left open

- **Iterators.** `iter`, `range` and `iter_from` return `Result<iterator>`, since opening
  the record is a walk that can fail, and each item is a `Result` too, as
  `fs::read_dir` does; an iterator ends after an error. They are named types:
  `FixedIter<'a, T, C>`, `Entries<'a, C>` (the delimited core's, items
  `(offset, entry)`) and `StringEntries<'a, T, C>` (the four string classes', decoding
  each entry with a `fn`). `iter_from` of the string classes searches and then reads
  from the same handle.
- **What edits return.** `FixedList::remove_at` returns the element, and
  `DelimitedList::remove_at` and `replace_at` the entry they took out; `Queue::pop` is
  built on that read. `DelimitedList::get_at` returns `Option`, `None` at the record's
  length; an offset past it, or inside an entry, is `NotAnEntry`.
- **Ranges.** `FixedList::range` (and the wrappers' by index) that ends past the length
  is `OutOfRange`; one that starts past its end is empty. `SortedMap::range` over keys
  is two searches on one handle; a start past the end gives none.
- **Keys by value.** `FixedKeyStringMap` takes its key by value (`SevenBitKey` is
  `Copy`), as the section 10 example calls it; the fixed-width classes take `&T`.
- **`SevenBitKey`** is a trait (`BITS`, `WIDTH = ceil(BITS / 7)`, `to_bits`, `from_bits`)
  with the four types of section 8. A key that decodes to more bits than its type holds
  (a `u32` whose first byte is `0x10` or more) is `Malformed` too.
- **Small additions:** `key()` on every descriptor, `is_found()` on `Search` and
  `EntrySearch`, `DelimitedList::entry_limit()`, and the constant
  `DEFAULT_MAX_ENTRY_LEN`. A `FixedWidth` type of width 0 fails to compile wherever a
  call uses it: making a descriptor (`at`, `key`) does not. `max_entry_len` on the two collated classes is not `const` (their
  collation is generic); on the others it is.
- **`SortedMap::insert` of a key that is there** overwrites only the value, through a
  `RecordMut` that is `finish`ed: one walk more than the search and the edit. The old
  value, and `get`'s, is taken in the comparator from the slot that compared `Equal`
  (copied through its bytes, since `V` need not be `Clone`), so no read follows the
  search.
- **`Sequence::next`** stores with `Tx::put`.
- **Every edit and `Tx::len` go through `codec::edit`**, and every read through
  `codec::Reader`, so the test counter sees them all. It counts opens (walks), reads,
  bytes and edits; the tests count the comparator's calls themselves.
- **Tests.** The client API's test setup moved to `test_support` as `client_caps`,
  `client_settings`, `client_cluster`, `client_cluster_with` and `client_partition`
  (with `rk` and `PLAIN`); `magoi/tests/support.rs` re-exports them under the old names,
  so its topic files are unchanged. A test-only `PartialEq for Error` compares by
  `Debug`. The model tests run in a `plain` partition for one seed and a `records`
  partition for another.

### Step reports

- **Step 2** (`codec`, `fixed`): every `FixedWidth` type at its extremes and middle; the
  `FixedList` model test (three seeds, six transactions of 40 calls, a list in arrival
  order and one kept sorted by `search_by` and `upper_bound_by`); the cost test over 11
  sizes up to 2,000 slots (comparator calls within `ceil(log2(n + 1))`, bytes within
  that many slots and 4,096, one open; `len` reads no bytes and `get` one slot); the
  malformed and empty cases.
- **Step 3** (`sorted`, `queue`): the model tests of the five wrappers and the sequence,
  a cost test of the wrappers' calls (one open and one search each, one more open for a
  map's overwrite), the sequence at `u64::MAX` and malformed, and a list of a type whose
  `Ord` looks at part of it (added in step 6, below).
- **Step 4** (`delimited`): the section 7 search, built as written, agreed with a linear
  scan at the first run, over 156 records (one entry, entries of one byte, empty
  entries, entries of 600 and 700 bytes, random ones) and 14 targets each, and with
  `mid` on a `0xFF` in records of one-byte entries. The model test (two seeds, entries
  ordered by their first byte so that `replace_at` keeps the order), the cost test (at
  most `floor(log2(b)) + 1` turns, and no more than the last byte and, a turn, the
  longest entry and 512 bytes), the limit, and the malformed and empty cases.
- **Step 5** (`strings`): the model test of the four classes together (a set under
  `AsciiCaseInsensitive`, a list under `Bytewise`, the two maps; strings with letters of
  both cases and two of more than one byte), duplicates under a collation and a closure
  as a collation, the limit on whole entries, the malformed entries, the empty cases,
  and the 7-bit keys at their extremes, in order, and refused when short, high or too
  large. After a review at the end, `each_string_call_reads_no_more_than_its_search`
  was added, which section 11 asks for: `get`, `insert`, `remove` and `contains` on
  the two maps and the set, over records of 18 to 48 KB, each open once and read no
  more than one search of section 7 may.
- **Step 6** (`together`): several collections in one transaction, the plan's example
  run, the composed index against a model (rows sharing strings; add, remove, rename
  and position), the batch, two clients in a `records` partition (one collection: the
  second `Conflict`; two: both merged; two `AppendLog` appends: in commit order, not in
  the order they began), a `transact` closure that another client's commit forces to
  run twice (one number taken, once), and views at five old heads.

**The mutations**, one at a time, each reverted from a copy before the next. The
counts are from a run after the review below, with its tests in:

| Mutation | Tests that failed |
| --- | --- |
| The fixed-width search's top bound one below `mid` | 8 (the fixed model, the cost tests, the sorted model, four in `together`) |
| The delimited search's top bound one below the entry's start (added after the review) | 13 |
| The delimited scan back stopping a byte late (the `0xFF` taken into the entry) | 13 |
| The terminator not written | 15 |
| `CollatedStringList::insert` at a lower bound | 1 (`duplicates_under_a_collation`) |
| `SortedList::insert` at a lower bound | none at first: equal `u16`s are the same bytes, so where an equal one goes cannot be seen. `equal_values_stay_in_the_order_they_came`, a list of a type whose `Ord` looks at its key alone, was added, and fails |

**The batch** (`together::a_batch_of_edits_in_one_commit`): 1,000 calls in one
transaction of a `records` partition, across a `SortedSet`, a `SortedMap`, a
`CollatedStringSet`, a `FixedKeyStringMap` and a `Queue`, all starting empty, then
compared with their models through a view. On the development PC:

| Calls | Before the commit | With the commit | Opens | Reads | Bytes read | Edits |
| ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| 1,000 | 14.6 ms | 0.93 s | 1,009 | 4,402 | 744,397 | 987 |
| 2,000 | 37.6 ms | 1.60 s | 2,030 | 10,522 | 2,399,424 | 1,982 |
| 3,000 | 69.7 ms | 2.38 s | 3,060 | 17,598 | 4,411,033 | 2,983 |

The test is set to 1,000: section 11 asked for "a few thousand" calls and a test of
about a second, and with 16-byte leaves the commit takes nearly all of the time (0.45
to 0.93 s over five runs).

After the commit, the test also makes 500 read-only calls (`contains` and `get`) on
the collections as stored, from a view of the new head, then 500 opens alone
(`is_empty`). Over three runs: the 500 calls took 48.5 to 49.8 ms (500 opens, 4,126
reads, 952,521 bytes read), and the 500 opens alone 3.5 to 3.6 ms.

- **Whether to keep a handle open over several calls (section 15) is not settled by
  this batch.** In the working tree a call costs 15 to 23 µs. On stored collections a
  call costs about 97 µs, of which its open is about 7 µs; the rest is the search's
  reads, about 1,900 bytes a call. So here the opens are under a tenth of a read
  call's cost. But the opens were timed after the reads, on branches the client had
  just read, all on a simulated cluster with 16-byte leaves and on the development
  PC; the project decides such questions from the second machine's numbers, on a
  real cluster.
- **Bytes read grow faster than calls**: about 740 a call at 1,000 and 1,470 at 3,000.
  That is the fixed-width search reading the range left once it is 4,096 bytes or less:
  a collection under 4 KB is read whole by every search. It is within the cost rule,
  and a smaller threshold would trade bytes for probes.

### Step 7

`docs/client/collections.md` is new, and `introduction.md` lists it. Its four snippets
and the `Snapshot` snippet of `introduction.md` were pasted as written into a throwaway
example, run on a `Magoi::local` system, and the example and its data deleted.
`CLAUDE.md` names the library under "Two kinds of work", the Architecture index, the
client guide's list and "Keeping it current", and lists this plan as built.
`.claude/rules/collections.md` is new; `.claude/rules/magoi.md` has `Snapshot` and the
moved test setup, which `.claude/rules/block-services.md` lists under `test_support`.
`docs/handoff.md` section 12 has the plan as built and not committed.

### After a review

A second reader (an agent, on 20 November 2026) reviewed the build, and found no
correctness bug. It found tests too weak to catch four mutations it ran, three errors
in the docs, and two claims of these notes that were not quite true. All were fixed
the same day:

- **Tests added**, and the reviewer's four surviving mutations each run again, and
  each now failing one or two tests:

  | Mutation | Test that now fails |
  | --- | --- |
  | `FixedIter` reading its next piece from `(next % per_piece) * WIDTH` | `fixed::iterators_read_forward_in_pieces_of_at_most_4096_bytes` (and the sorted cost test) |
  | `read_entry` reading from the offset to the record's end | `delimited::calls_by_offset_read_their_entry_and_one_piece_at_most` |
  | `Queue::pop` reading the whole record first | `queue::queue_and_log_calls_read_one_slot_at_most` |
  | `Entries`, or `FixedIter`, reading all that is left at once | the delimited and the fixed-width piece tests above |

  The new tests: iterators over 16,000 bytes and over slots of 3 bytes, counted piece
  by piece, and a first item that reads one piece; what `set`, `remove_at`,
  `insert_at`, `push`, `get` and `len` open and read; `Queue::pop`, `peek`, `push`,
  `len` and `AppendLog::append` (which opens nothing) and `get`; `get_at`,
  `replace_at`, `remove_at`, `insert_at`, `upper_bound_by` and the first item of
  `iter_from` on a delimited record of 2,000 entries, and its whole iteration in pieces;
  `SortedMap::range` (two searches before its first pair, and the pairs right);
  `CollatedStringList::insert` and `remove` in the strings cost test; and the missing
  record for `SortedList`, `SortedSet`, `SortedMap`, `Queue` and `AppendLog`.
- **A `FixedWidth` type of width 0** compiled with `AppendLog::append`, which appended
  nothing. `encode` now reads the width through the same compile-time check as every
  read, so it fails to compile there too (checked with a program outside the
  repository).
- **The guide**: section 5 said every call opens its record once; it now names the
  three that differ (`FixedList::set` and a `SortedMap::insert` of a key that is there
  walk twice; `AppendLog::append` opens nothing). Section 2 now says what `range`
  takes on each class, and that `get_at` gives `None` at the record's end; section 3
  that `WIDTH` must be at least 1. The rustdoc of `SortedMap` and of `FixedList::set`
  names the extra walk.
- **These notes** now list `is_found`, say where width 0 fails, and have the delimited
  search's bounds among the mutations.

The reviewer also noted three things it judged as in the plan, and left as they are:
an edit away from the end of a delimited record that does not end in `0xFF` succeeds,
since only the offset is checked (section 7); a string map's replaced value is a
delete and then an insert, so a failure of the tree between the two leaves the key
out of the transaction, though every check comes before the first edit (section 15
lists `Tx::replace`); and `Entries` scans its whole buffer again after each refill,
which costs about `L² / 8192` comparisons for an entry of `L` bytes, and matters only
far over the default limit.
