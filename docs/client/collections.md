# Client guide: collections

`db::collections` is a library of collection classes, each stored in one record of a
partition: lists, sets and maps of fixed-width elements, and sets, lists and maps of
strings. A data model builds its tables and indexes from them. The library is itself a
client: it is built on the public calls of `db::magoi` and nothing below them, and its
calls run on the reference model's handle, so everything in
[`introduction.md`](introduction.md) and [`transactions.md`](transactions.md) holds
for it.

The rustdoc in `src/collections.rs` and `src/collections/` is the reference for each
call.

## 1. The model

- **A collection is one record.** The record holds the elements and nothing else: no
  count, no type tag, no header of any kind.
- **An empty collection is a missing record.** Removing the last element removes the
  record, and there is nothing to tell "empty" from "never made".
- **A collection is opened by making a descriptor**, which costs nothing and reads
  nothing: `SortedList::<u32>::at(key)`. A descriptor holds the record's key and what is
  needed to read it (a collation, an entry limit), never a transaction or data. It is
  `Copy` when what it holds is, can be a field of the model's own structs, and is still
  good in the next attempt of a commit loop.
- **Every call takes the transaction or view it works on.** Reads take
  `&impl Snapshot` (a `named::Tx` or a `named::View`,
  [`introduction.md`](introduction.md), section 4); edits take `&mut impl Edit`, which
  a `named::Tx` is. Nothing is borrowed between calls, so any number of collections are
  used in one transaction. A data model's merge function can make the same calls on the
  tree it merges, a `Merge` ([`merge-functions.md`](merge-functions.md), section 4):
  `named` keeps its catalog of names in a `CollatedStringSet` so.
- **You choose every record key.** The library never allocates or derives one.
- **Nothing is stored about a collection but its elements.** The element type, the
  collation and the entry limit live in the code that opens it. Opening a record as
  something else is not detected: searches give wrong answers and inserts break the
  order.

```rust
use db::collections::{Bytewise, CollatedStringSet, SortedMap};
use db::magoi::RecordKey;
use db::model::named;

let ages: SortedMap<u64, u32> = SortedMap::at(RecordKey::from_u128(100));
let names = CollatedStringSet::at(RecordKey::from_u128(101), Bytewise).max_entry_len(256);

let mut tx = named::begin(&db1)?;
ages.insert(&mut tx, &7, &31)?;                 // an edit takes `&mut tx`
names.insert(&mut tx, "ann")?;
assert_eq!(ages.get(&tx, &7)?, Some(31));       // a read takes `&tx`
tx.commit()?;

let view = named::view(&db1)?;
assert!(names.contains(&view, "ann")?);
let all: Vec<(u64, u32)> = ages.iter(&view)?.collect::<Result<_, _>>()?;
assert_eq!(all, [(7, 31)]);
```

## 2. The classes

| Class | Elements | Order | Calls |
| --- | --- | --- | --- |
| `FixedList<T>` | fixed-width | as inserted | `len`, `is_empty`, `get`, `set`, `insert_at`, `remove_at`, `push`, `iter`, `range`, `range_rev`, `search_by`, `upper_bound_by` |
| `SortedList<T>` | fixed-width | `T`'s, duplicates kept | `insert`, `remove`, `contains`, `index_of`, `len`, `is_empty`, `get`, `iter`, `range` |
| `SortedSet<T>` | fixed-width | `T`'s, duplicates refused | as `SortedList`; `insert` says whether it added |
| `SortedMap<K, V>` | a key and a value | by `K`, one slot a key | `insert`, `get`, `remove`, `len`, `is_empty`, `get_at`, `iter`, `range` |
| `Queue<T>` | fixed-width | arrival | `push`, `pop`, `peek`, `len`, `is_empty` |
| `AppendLog<T>` | fixed-width | arrival | `append`, `get`, `len`, `is_empty`, `iter`, `range` |
| `Sequence` | one `u64` | none | `next`, `current` |
| `DelimitedList` | byte strings | the caller's comparator | `search_by`, `upper_bound_by`, `get_at`, `insert_at`, `remove_at`, `replace_at`, `iter_from`, `is_empty` |
| `CollatedStringSet<L>` | strings | a collation, duplicates refused | `insert`, `remove`, `contains`, `is_empty`, `iter`, `iter_from` |
| `CollatedStringList<L>` | strings | a collation, duplicates kept | as the set |
| `StringStringMap` | a string key and value | by key, as bytes | `insert`, `get`, `remove`, `is_empty`, `iter`, `iter_from` |
| `FixedKeyStringMap<K>` | a number key and a string | by key | `insert`, `get`, `remove`, `is_empty`, `iter`, `iter_from` |

- `FixedList` and `DelimitedList` are the two *cores*, which read and edit records.
  Every other class wraps one and adds an order or an entry format.
- A list keeps duplicates; a set refuses them. In a sorted list an equal value goes
  after the ones there, so equal values stay in the order they came, and `remove`
  takes out the first.
- The maps' `insert` returns the old value; `remove` returns the value removed.
- `iter`, `range` and `iter_from` return `Result<iterator>`: opening the record can
  fail, and so can each item, so each item is a `Result` too. After an error the
  iterator ends. An iterator borrows the snapshot, so its collection cannot be edited
  while it lives.
- `range` takes indexes on `FixedList`, `SortedList`, `SortedSet` and `AppendLog`: a
  range that ends past the length is `OutOfRange`, and one that starts past its end is
  empty. On `SortedMap` it takes keys (any range of `K`), and makes two searches before
  the first pair is read; a range that starts past its end is empty there too.
- `FixedList::range_rev` gives what `range` gives for the same range, last to first,
  reading backward in pieces of up to 4,096 bytes, each the one that ends where the
  last began; it refuses a range as `range` does. Its iterator is a `FixedIter`, as
  `range`'s.
- `get` and `get_at` past the end give `None`, and so does `DelimitedList::get_at` at
  the record's length; an offset inside an entry, or past the length, is `NotAnEntry`.
  An edit by index past the end is `OutOfRange`.
- `FixedList` and `DelimitedList` take a comparator, `cmp(element)`, which says how the
  element compares with what is searched for, as `slice::binary_search_by` does. It
  returns `Result<Ordering, Error>`, since it may read other records through the same
  snapshot. Only calls that read take one.
- `SortedList`, `SortedSet` and `SortedMap` have no call that takes a comparator or a
  place to edit at. A list in an order other than `T`'s own is a `FixedList`.
- `Sequence::next` adds one and returns it, so the first is 1; a missing record counts
  as 0. At `u64::MAX` it fails `Overflow`.

## 3. Fixed-width elements

A fixed-width collection is a record of slots of `T::WIDTH` bytes, back to back. A record
whose length is not a whole number of slots is `Malformed`.

| Type | Stored as |
| --- | --- |
| `u8` to `u128` | big-endian |
| `i8` to `i128` | big-endian, with the sign bit flipped |
| `[u8; N]` | as it is |
| `RecordKey` | its `u128` |
| `(A, B)` | `A`, then `B` |

Byte order is value order for every one of them. A type of your own implements the
trait `FixedWidth` (`WIDTH`, `encode`, `decode`); its `WIDTH` must be at least 1, and a
type of width 0 fails to compile where a call uses it. The library compares decoded values
with `Ord`, never bytes, so a type of your own need not keep byte order; its `Ord` may
also call two different values equal, and a sorted list then keeps them in the order
they came.

```rust
use db::collections::{FixedList, Search};

let scores: FixedList<i32> = FixedList::at(RecordKey::from_u128(110));
let mut tx = named::begin(&db1)?;
for v in [-5, 3, 3, 9] {
    scores.push(&mut tx, &v)?;                             // kept in ascending order
}
let at = scores.upper_bound_by(&tx, |e| Ok(e.cmp(&3)))?;   // after the equal ones
scores.insert_at(&mut tx, at, &3)?;
assert_eq!(scores.search_by(&tx, |e| Ok(e.cmp(&3)))?, Search::Found(1));
assert_eq!(scores.search_by(&tx, |e| Ok(e.cmp(&4)))?, Search::Missing(4));
assert_eq!(scores.remove_at(&mut tx, 0)?, -5);
tx.commit()?;
```

`push` is an ordinary insert at the end. `AppendLog::append` is an explicit append
(`Edit::append`): in a `named` partition, appends by two clients to one log merge, the
later commit's elements landing after the earlier's, where two `push`es to one list
conflict. `append` reads nothing, so it does not check the record. The log has no
`compact`: a log that many small commits built up has many small leaves, and
`tx.compact(log.key())` packs them, at a cost that grows with the part it rewrites.

## 4. Strings

A delimited collection is a record of *entries*: bytes that hold no `0xFF`, each followed
by one `0xFF`. A record that does not end in `0xFF` is `Malformed`. There is no count
and no access by position: a place is a byte offset, the start of an entry.

The string classes store UTF-8, which never holds `0xFE` or `0xFF`, so nothing is
escaped:

| Class | Entry | Compared by |
| --- | --- | --- |
| `CollatedStringSet<L>`, `CollatedStringList<L>` | the string | the collation `L` |
| `StringStringMap` | key, `0xFE`, value | the key, as bytes |
| `FixedKeyStringMap<K>` | the key seven bits to a byte, then the value | the key |

- **A collation** is the trait `Collation` (`compare(&self, a, b) -> Ordering`), which any
  `Fn(&str, &str) -> Ordering` implements. The library gives `Bytewise` and
  `AsciiCaseInsensitive`. Give the same one every time the collection is opened.
- **A duplicate in a set is a string the collation calls `Equal`.** Under
  `AsciiCaseInsensitive`, "a" and "A" are one element, and the first one inserted stays.
- **`FixedKeyStringMap`'s keys** are `u32`, `u64`, `u128` and `RecordKey` (the trait
  `SevenBitKey`), stored in 5, 10, 19 and 19 bytes. Every byte is below `0x80`.
- **`iter_from(s, from)`** starts at the first element that does not compare `Less` than
  `from`: a string for the collated classes, a key for the maps.
- **An entry that is not UTF-8**, a `StringStringMap` entry with no `0xFE`, and a
  `FixedKeyStringMap` entry that does not start with a key are `Malformed` when read.
- **A large value** does not belong in one of these. Store it in a record of its own and
  keep that record's key in the map.

**The entry limit.** Each delimited collection has a limit on an entry's length, which
counts its bytes without the `0xFF`: the whole of `key 0xFE value` for a
`StringStringMap`, and the key's bytes and the value for a `FixedKeyStringMap`. The
default is 1,024; `max_entry_len(n)` on the descriptor sets another. An insert over it
fails `EntryTooLong`, and changes nothing. The limit is checked on insert and nowhere
else: it is not stored, and a search never depends on it, so it can change at any time,
and an entry put in under a larger limit stays readable.

```rust
use db::collections::{AsciiCaseInsensitive, Error, StringStringMap};

let tags = CollatedStringSet::at(RecordKey::from_u128(120), AsciiCaseInsensitive);
let config = StringStringMap::at(RecordKey::from_u128(121)).max_entry_len(64);
let mut tx = named::begin(&db1)?;
assert!(tags.insert(&mut tx, "Rust")?);
assert!(!tags.insert(&mut tx, "rust")?);                    // equal under the collation
assert_eq!(config.insert(&mut tx, "mode", "fast")?, None);
assert_eq!(config.insert(&mut tx, "mode", "safe")?, Some("fast".to_string()));
let long = "x".repeat(100);
assert!(matches!(config.insert(&mut tx, "mode", &long), Err(Error::EntryTooLong { .. })));
tx.commit()?;
let view = named::view(&db1)?;
let all: Vec<String> = tags.iter(&view)?.collect::<Result<_, _>>()?;
assert_eq!(all, ["Rust"]);
assert_eq!(config.get(&view, "mode")?.as_deref(), Some("safe"));
```

`DelimitedList` itself takes any bytes without `0xFF` (`ReservedByte` otherwise), in an
order its caller's comparator defines, and keeps duplicates. Its calls work by offset:
`search_by` returns `EntrySearch::Found { offset, entry }` or `Missing { offset }`, and
`get_at`, `insert_at`, `remove_at`, `replace_at` and `iter_from` take an offset that must
be an entry's start, or fail `NotAnEntry`. It is for formats the four classes do not
cover.

## 5. What a call costs

No call takes time that grows with the collection's length, except iteration, which
costs what it returns. No call reads a whole record (`get` on a transaction or a view
does, so the library never calls it).

- **Opening the record** is one walk of the tree. It gives the length, so `len` and
  `is_empty` cost that and nothing more. Every call opens its record once but one:
  `AppendLog::append` opens nothing, since an explicit append walks only to the
  record's end. Each edit is a walk of its own besides. An overwrite in place
  (`FixedList::set`, a `SortedMap::insert` of a key that is there) is one edit,
  `Edit::overwrite`, so those calls too open their record once.
- **A fixed-width search** of `n` slots makes at most `ceil(log2(n + 1))` comparisons,
  each on one slot read at its offset, and once 4,096 bytes or less are left reads them
  at once. So a collection of up to 4,096 bytes is read whole by each search.
- **A delimited search** of a record of `b` bytes makes at most `floor(log2(b)) + 1`
  turns. Each turn lands on a byte and reads the whole entry it is in, scanning back and
  forward for `0xFF` in pieces of 256 bytes: no more than its entry and two pieces. That
  stays within the limit only if every insert kept it; a long entry put in under a
  larger limit makes every turn that lands in it read it all.
- **`insert`, `remove`, `contains`, `get` on the sorted and string classes** are one
  search and, for an edit, one edit of the tree (two for a map's replaced value: a
  delete and an insert; a `SortedMap` overwrites a value in place).
- **The composed index below** opens the map of rows for every probe of the index.

Batch what you can into one transaction. Calls inside one are cheap: a test of a
thousand calls across five collections, in one transaction on a simulated cluster with
16-byte leaves, took about 15 ms before its commit (development PC, 20 November 2026).

## 6. Transactions and conflicts

The library has no concurrency logic, and runs nothing again. A transaction works on
its snapshot and sees nobody else's edits; what happens to two that edit one collection
is the partition type's business at commit ([`merge-functions.md`](merge-functions.md)):

- In a `named` partition, two transactions that edit the same collection: the second
  to commit gets `Conflict`, with the collection's key as the detail. Two that edit
  different collections both go through. Appends to one `AppendLog` merge, in commit
  order.
- A `Sequence` is one record, so two transactions that take a number from it conflict,
  and no number is given twice.
- Collections that different clients change often belong in different records.

To run a rejected transaction again, begin a new one on the new head and make its calls
again, as the loop in [`transactions.md`](transactions.md), section 7, does. The
descriptors can be made once, outside it.

`collections::Error` wraps `magoi::Error` as `Error::Magoi` and implements
`From<magoi::Error>` and `From<io::Error>`, so `?` works on both in a function that
returns it, the closure of a commit loop among them. A refusal of the `named` handle,
such as a collection opened at a system key, comes back as `Error::Magoi` holding
`magoi::Error::Model`, which `named::Error::of` reads. The other variants:
`Malformed { key, why }`, `EntryTooLong`, `ReservedByte`, `OutOfRange` (an index past
the end of a fixed-width collection), `NotAnEntry` and `Overflow`.

## 7. Building on them: an index of strings

A list of strings has no position. To get one, keep the rows in a
`FixedKeyStringMap` from row id to string, and a `FixedList` of row ids kept in the
order of the rows' strings: its slots are 8 bytes, so it has `len` and `get(i)`.

```rust
use db::collections::FixedKeyStringMap;

let rows: FixedKeyStringMap<u64> = FixedKeyStringMap::at(RecordKey::from_u128(130));
let by_name: FixedList<u64> = FixedList::at(RecordKey::from_u128(131));

let mut tx = named::begin(&db1)?;
for (id, name) in [(8, "bee"), (3, "ant"), (5, "bee")] {
    rows.insert(&mut tx, id, name)?;                         // the row first
    let place = by_name.search_by(&tx, |&other| {
        let other_name = rows.get(&tx, other)?.expect("an indexed row exists");
        Ok(other_name.as_str().cmp(name).then(other.cmp(&id)))
    })?;
    by_name.insert_at(&mut tx, place.index(), &id)?;         // then its id
}
tx.commit()?;
let view = named::view(&db1)?;
let ids: Vec<u64> = by_name.iter(&view)?.collect::<Result<_, _>>()?;
assert_eq!(ids, [3, 5, 8]);                                  // "ant", then "bee" by id
assert_eq!(by_name.get(&view, 1)?, Some(5));
```

- **The comparator ends with the id.** Two rows can hold the same string; ordering by
  string and then id gives every row one place, so finding row 8 in the index is one
  search.
- **The order of the edits matters.** The comparator reads the row of every id it
  probes, the one searched for included. So a row goes in the map before its id goes in
  the index, and its id comes out of the index while the row is still in the map. To
  change a row's string: take the id out, change the string, put the id back.
- **It is a `FixedList`, not a `SortedList`**: the order is the model's, not the ids'
  own.
- **A search by string is a search inside a search**: about `log2(rows)` probes of the
  index, each opening the map and searching it.
- **Nothing ties the two records together.** Edit both in one transaction.

## 8. What the library does not do

- It does not check that a collection is opened as what it is: the same element type,
  collation and key every time are the model's job.
- It does not check the order. A comparator that disagrees with the stored order, or an
  `insert_at` or `replace_at` at the wrong place, leaves a collection whose searches
  are wrong.
- It does not allocate keys, nor tie one record to another.
- It has no count or access by position for strings, and no iteration backwards.
- It does not stop two transactions conflicting, and does not run one again.
- It stores nothing but UTF-8 in the string classes. `DelimitedList` takes any bytes
  without `0xFF`.
- It has no floating-point elements, and no values that are not strings in the
  delimited classes.
- An index or offset is good until the next edit of that collection: `search_by`
  returns a place, and `insert_at` trusts it.
