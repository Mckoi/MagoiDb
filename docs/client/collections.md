# Client guide: collections

`magoidb::collections` provides collection types stored in single partition records: fixed-width lists, sets, and maps, as well as string sets, lists, and maps. Data models build their tables and indexes on top of these collections.

The library is itself a client: it is built strictly on the public API of `magoidb::engine` and nothing below it. Its operations run on the reference model's handle (`named`), so all rules in [`introduction.md`](introduction.md) and [`transactions.md`](transactions.md) apply.

For full method signatures and details, see the rustdoc in `src/collections.rs` and `src/collections/`.

## 1. The model

- **One collection per record.** A collection is stored in a single record containing only its elements—no element count, type tag, or header of any kind.
- **Empty collections are absent records.** Removing the last element deletes the record. An empty collection is indistinguishable from one that was never created.
- **Descriptors are lightweight.** Opening a collection constructs a descriptor such as `SortedList::<u32>::at(key)`, which performs no I/O and has zero runtime cost. A descriptor holds only the record key and any read parameters (such as a collation or entry length limit)—never a transaction or element data. It implements `Copy` whenever its configuration fields do, can be stored in model structs, and remains valid across retry attempts in a commit loop.
- **Transactions and views are passed per call.** Read methods accept `&impl Snapshot` (such as `named::Tx` or `named::View`; see [`introduction.md`](introduction.md), section 4), and write methods accept `&mut impl Edit` (such as `named::Tx`). Because descriptors do not borrow the transaction between calls, any number of collections can be used in the same transaction. A data model's merge function can also call these methods on the `Merge` tree it is merging ([`merge-functions.md`](merge-functions.md), section 4); for example, `named` stores its name catalog in a `CollatedStringSet`.
- **You choose every record key.** The library never allocates or derives keys.
- **No schema is stored.** Only the elements are written to the record; the element type, collation, and entry limit live solely in application code. Opening a record as a different type or with a different collation is not detected—searches will return wrong results and inserts will break the ordering.

```rust
use magoidb::collections::{Bytewise, CollatedStringSet, SortedMap};
use magoidb::engine::RecordKey;
use magoidb::model::named;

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

| Class | Elements | Order | Methods |
| --- | --- | --- | --- |
| `FixedList<T>` | fixed-width | insertion order | `len`, `is_empty`, `get`, `set`, `insert_at`, `remove_at`, `push`, `iter`, `range`, `range_rev`, `search_by`, `upper_bound_by` |
| `SortedList<T>` | fixed-width | `T`'s `Ord`, duplicates allowed | `insert`, `remove`, `contains`, `index_of`, `len`, `is_empty`, `get`, `iter`, `range` |
| `SortedSet<T>` | fixed-width | `T`'s `Ord`, duplicates rejected | same as `SortedList`; `insert` returns whether the element was added |
| `SortedMap<K, V>` | key-value pairs | by `K`, one entry per key | `insert`, `get`, `remove`, `len`, `is_empty`, `get_at`, `iter`, `range` |
| `Queue<T>` | fixed-width | FIFO (arrival order) | `push`, `pop`, `peek`, `len`, `is_empty` |
| `AppendLog<T>` | fixed-width | FIFO (arrival order) | `append`, `get`, `len`, `is_empty`, `iter`, `range` |
| `Sequence` | single `u64` | none | `next`, `current` |
| `DelimitedList` | byte strings | caller's comparator | `search_by`, `upper_bound_by`, `get_at`, `insert_at`, `remove_at`, `replace_at`, `iter_from`, `is_empty` |
| `CollatedStringSet<L>` | UTF-8 strings | collation `L`, duplicates rejected | `insert`, `remove`, `contains`, `is_empty`, `iter`, `iter_from` |
| `CollatedStringList<L>` | UTF-8 strings | collation `L`, duplicates allowed | same as `CollatedStringSet` |
| `StringStringMap` | string key and value | by key bytes | `insert`, `get`, `remove`, `is_empty`, `iter`, `iter_from` |
| `FixedKeyStringMap<K>` | numeric key and string value | by key value | `insert`, `get`, `remove`, `is_empty`, `iter`, `iter_from` |

- **Core classes and wrappers:** `FixedList` and `DelimitedList` are the two core classes that read and edit records directly. Every other class wraps one of these two and adds an ordering rule or entry format.
- **Duplicates:** Lists retain duplicate elements; sets reject them. In a sorted list, an equal element is inserted after any existing equal elements (preserving insertion order), and `remove` removes the first matching element.
- **Map return values:** On map classes, `insert` returns the previous value (if any), and `remove` returns the removed value (if any).
- **Iterators:** `iter`, `range`, and `iter_from` return `Result<Iterator, Error>` because opening the record can fail. Each item yielded by the iterator is also a `Result`, because subsequent reads can fail. Once an iterator yields an error, it terminates. Because an iterator borrows the snapshot, the collection cannot be edited while the iterator is alive.
- **Range queries (`range`):**
  - On `FixedList`, `SortedList`, `SortedSet`, and `AppendLog`, `range` takes element indices. A range whose end exceeds the collection's length fails with `Error::OutOfRange`; a range whose start is past its end yields an empty iterator.
  - On `SortedMap`, `range` takes key bounds (any `RangeBounds<K>`) and performs two binary searches before reading the first pair. A range whose start is past its end also yields an empty iterator.
- **Reverse range iteration (`FixedList::range_rev`):** Yields the same elements as `range` in reverse order (last to first), reading backward in chunks of up to 4,096 bytes where each chunk ends where the previous chunk began. It validates bounds identically to `range` and returns the same `FixedIter` iterator type.
- **Out-of-bounds reads and edits:** `get` and `get_at` return `None` for indices past the end. `DelimitedList::get_at` also returns `None` when given the record's exact byte length (EOF); an offset inside an entry or past the record's length fails with `Error::NotAnEntry`. Index-based edits past the end fail with `Error::OutOfRange`.
- **Comparators:** `FixedList` and `DelimitedList` accept a comparator closure `cmp(element)` that reports how an element compares with the search target, following the convention of `slice::binary_search_by`. The comparator returns `Result<Ordering, Error>` so it can read other records through the same snapshot. Only read methods accept a comparator.
- **Fixed ordering on sorted wrappers:** `SortedList`, `SortedSet`, and `SortedMap` do not accept custom comparators or positional edits. Use `FixedList` for a list ordered by anything other than `T`'s `Ord` implementation.
- **Sequences:** `Sequence::next` increments the counter by 1 and returns the new value, so the first call returns `1` (a missing record counts as `0`). Calling `next` when the value is `u64::MAX` fails with `Error::Overflow`.

## 3. Fixed-width elements

A fixed-width collection is stored as contiguous slots of `T::WIDTH` bytes. A record whose byte length is not an exact multiple of `T::WIDTH` fails with `Error::Malformed`.

| Type | Stored representation |
| --- | --- |
| `u8` to `u128` | big-endian |
| `i8` to `i128` | big-endian, with the sign bit flipped |
| `[u8; N]` | verbatim bytes |
| `RecordKey` | its `u128` representation (big-endian) |
| `(A, B)` | `A` followed by `B` |

For every built-in type above, unsigned byte order matches value order.

Custom types can implement the `FixedWidth` trait (`WIDTH`, `encode`, `decode`). `WIDTH` must be at least 1; a zero-width type fails to compile wherever a collection method uses it. The library compares decoded values using `Ord`, never raw bytes, so a custom type does not need its byte representation to match its sort order. If a custom `Ord` implementation treats two distinct values as equal, a sorted list preserves them in insertion order.

```rust
use magoidb::collections::{FixedList, Search};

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

**`push` vs. `AppendLog::append`:** `FixedList::push` performs an ordinary insert at the end of the record, so two concurrent `push`es to the same list in a `named` partition conflict. `AppendLog::append` performs an explicit append (`Edit::append`): in a `named` partition, concurrent appends by two clients to the same `AppendLog` merge cleanly, with the later commit's elements placed after the earlier commit's. Because `append` reads nothing, it does not validate existing record contents. `AppendLog` has no `compact` method—a log built from many small commits accumulates many small leaves, and calling `tx.compact(log.key())` repacks them at a cost proportional to the portion rewritten.

## 4. Strings

A delimited collection is a record of *entries*: byte sequences containing no `0xFF` bytes, each terminated by a single `0xFF` byte. A non-empty record that does not end with `0xFF` fails with `Error::Malformed`. Delimited collections maintain no element count and support no positional indexing; positions are byte offsets pointing to the start of an entry.

The string classes store UTF-8 text, which never contains `0xFE` or `0xFF`, so no escaping is required:

| Class | Entry format | Comparison key |
| --- | --- | --- |
| `CollatedStringSet<L>`, `CollatedStringList<L>` | UTF-8 string | collation `L` |
| `StringStringMap` | `key`, `0xFE`, `value` | `key` bytes (bytewise) |
| `FixedKeyStringMap<K>` | key (7 bits per byte), then `value` | key value |

- **Collations:** Defined by the `Collation` trait (`compare(&self, a, b) -> Ordering`), which is automatically implemented for any `Fn(&str, &str) -> Ordering`. The library provides `Bytewise` and `AsciiCaseInsensitive`. Pass the same collation every time the collection is opened.
- **Duplicate detection in sets:** Two strings are considered duplicates if the collation returns `Ordering::Equal`. Under `AsciiCaseInsensitive`, `"a"` and `"A"` are treated as the same element, and the first one inserted is kept.
- **`FixedKeyStringMap` keys:** Supported key types are `u32`, `u64`, `u128`, and `RecordKey` (via the `SevenBitKey` trait), encoded in 5, 10, 19, and 19 bytes respectively. Every encoded key byte is strictly less than `0x80`.
- **`iter_from(s, from)`:** Starts at the first element that does not compare `Ordering::Less` than `from` (a string for the collated classes, or a key for the maps).
- **Malformed entries:** An entry that is not valid UTF-8, a `StringStringMap` entry missing `0xFE`, or a `FixedKeyStringMap` entry that does not begin with a valid key fails with `Error::Malformed` when read.
- **Large values:** Do not store large values directly in delimited collections. Store large payloads in their own records and keep those record keys in the map.

**Entry length limit:** Every delimited collection enforces a maximum entry length in bytes, excluding the terminating `0xFF`. For `StringStringMap`, this covers `key`, `0xFE`, and `value`; for `FixedKeyStringMap`, it covers both the encoded key bytes and the value. The default limit is 1,024 bytes, and `.max_entry_len(n)` on the descriptor overrides it. Inserting an entry over the limit fails with `Error::EntryTooLong` and leaves the record unchanged. The limit is checked only on insert—it is not persisted in the record and searches do not depend on it, so it can be changed at any time and entries previously inserted under a larger limit remain readable.

```rust
use magoidb::collections::{AsciiCaseInsensitive, Error, StringStringMap};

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

**Using `DelimitedList` directly:** `DelimitedList` accepts arbitrary byte slices containing no `0xFF` (failing with `Error::ReservedByte` otherwise), ordered by the caller's comparator, and retains duplicates. Its methods operate on byte offsets: `search_by` returns `EntrySearch::Found { offset, entry }` or `EntrySearch::Missing { offset }`, and `get_at`, `insert_at`, `remove_at`, `replace_at`, and `iter_from` require an offset pointing to the start of an entry (failing with `Error::NotAnEntry` otherwise). Use `DelimitedList` for custom entry formats not covered by the four string classes.

## 5. What a call costs

No operation takes time proportional to the collection's total size except iteration, whose cost is proportional to the elements returned. The library never reads an entire record upfront (it never calls `get` on a transaction or view).

- **Opening a record:** Opening a record requires one B-tree walk and yields the record's length, so `len` and `is_empty` cost only that single walk. Every method opens its record once except `AppendLog::append`, which opens nothing because an explicit append walks directly to the record's end. Each mutating operation performs an additional tree walk for the edit itself. In-place overwrites (`FixedList::set`, and `SortedMap::insert` when updating an existing key) perform a single `Edit::overwrite` edit, so those calls also open their record only once.
- **Fixed-width binary search:** Searching `n` slots performs at most `ceil(log2(n + 1))` comparisons. Each comparison reads one slot at its byte offset until 4,096 bytes or fewer remain in the search window, at which point the remaining bytes are read in a single I/O and searched in memory. As a result, a collection of 4,096 bytes or less is read in full on every search.
- **Delimited binary search:** Searching a record of `b` bytes takes at most `floor(log2(b)) + 1` steps. Each step lands on a byte offset and reads the full entry containing it by scanning backward and forward for `0xFF` in 256-byte chunks—reading at most the entry itself plus two 256-byte chunks. This bound holds only if all entries obey the entry length limit; an oversized entry inserted under a larger limit forces every step that lands in it to read the entire entry.
- **Sorted and string operations:** `insert`, `remove`, `contains`, and `get` on the sorted and string classes perform one binary search, plus one tree edit for mutating calls. Replacing an existing value in `StringStringMap` or `FixedKeyStringMap` takes two tree edits (a delete followed by an insert), whereas `SortedMap` overwrites an existing key's value in place with one edit.
- **Composed secondary index:** In the secondary-index pattern in section 7, every binary-search probe of the index opens the row map to fetch the string for comparison.

Batch as many operations as practical into a single transaction. Calls within a transaction are inexpensive: a benchmark of 1,000 calls across five collections in one transaction on a simulated cluster with 16-byte leaves took about 15 ms before commit (development PC, 20 November 2026).

## 6. Transactions and conflicts

The library contains no concurrency-control logic and never retries operations automatically. A transaction reads from its own snapshot and does not see concurrent edits; how conflicting edits to the same collection are resolved at commit time is determined by the partition's merge function ([`merge-functions.md`](merge-functions.md)):

- In a `named` partition, if two concurrent transactions edit the same collection, the second to commit fails with `Conflict`, reporting the collection's key as the conflict detail. Transactions that edit different collections both commit cleanly. Concurrent appends to the same `AppendLog` merge in commit order.
- Because a `Sequence` lives in a single record, two concurrent transactions that request a number from it conflict, guaranteeing that no number is issued twice.
- Place collections that different clients modify frequently in separate records to avoid contention.

To retry a rejected transaction, start a new transaction on the new head and replay the calls, as shown in the retry loop in [`transactions.md`](transactions.md), section 7. Descriptors can be constructed once outside the loop.

**Error handling:** `collections::Error` wraps `engine::Error` in `Error::Engine` and implements `From<engine::Error>` and `From<io::Error>`, so `?` works seamlessly in functions returning `collections::Error` (including commit-loop closures). Refusals from the `named` handle—such as opening a collection at a system key—come back as `Error::Engine` wrapping `engine::Error::Model`, which `named::Error::of` inspects. The remaining error variants are:

- `Malformed { key, why }`
- `EntryTooLong`
- `ReservedByte`
- `OutOfRange` (an index past the end of a fixed-width collection)
- `NotAnEntry`
- `Overflow`

## 7. Building on them: an index of strings

Delimited string collections do not support positional access. To index strings by position, store the rows in a `FixedKeyStringMap` mapping row ID to string, and maintain a `FixedList` of row IDs sorted by each row's string. Because each slot in `FixedList<u64>` is 8 bytes, the index supports `len` and `get(i)`.

```rust
use magoidb::collections::FixedKeyStringMap;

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

- **Break ties with the row ID.** Multiple rows may share the same string. Ordering by string and then row ID gives every row a unique position, so finding a specific row (such as row 8) takes a single search.
- **Edit order matters.** The comparator reads the row for every ID it probes, including the target row. Insert a row into `rows` *before* inserting its ID into `by_name`, and remove its ID from `by_name` *before* removing the row from `rows`. To update a row's string: remove the ID from the index, update the string in the map, and re-insert the ID into the index.
- **Use `FixedList`, not `SortedList`.** The index is ordered by the model's string values, not by the numeric row IDs themselves.
- **Nested search cost.** Searching by string performs a search inside a search: roughly `log2(rows)` probes of the index, each opening and searching `rows`.
- **No automatic link between records.** Update both records in the same transaction to keep them consistent.

## 8. What the library does not do

- **No schema or type checks:** The library does not verify that a record is opened with the same collection class, element type, collation, and key every time. Enforcing consistency is the model's responsibility.
- **No order validation:** The library does not verify that stored elements match the comparator's order. Using an inconsistent comparator, or calling `insert_at` or `replace_at` at the wrong position, leaves a collection whose binary searches return wrong results.
- **No key allocation or record linking:** The library does not allocate keys or tie one record to another.
- **No string counts, positional access, or reverse iteration on strings:** Delimited string collections have no element count, no access by position, and no reverse iteration (only `FixedList` provides `range_rev`).
- **No conflict prevention or automatic retries:** The library does not prevent concurrent transactions from conflicting and does not retry rejected commits.
- **UTF-8 only in string classes:** The four string classes store only valid UTF-8. `DelimitedList` accepts arbitrary byte slices containing no `0xFF`.
- **No floating-point or non-string delimited values:** Floating-point types are not supported as fixed-width elements, and the delimited wrapper classes store only string values.
- **No stale-position checks:** An index or offset is valid only until the next edit to that collection. `search_by` returns a position, and `insert_at` trusts it without re-verifying.
