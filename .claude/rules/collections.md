---
paths:
  - "src/collections.rs"
  - "src/collections/**"
  - "docs/collections-plan.md"
---

# Collections (`src/collections.rs`, `docs/collections-plan.md`)

This library stores lists, sets, maps, queues and counters, each in one record of a partition. Applications use it on a transaction or a view. The models use it too: the catalog of `named`, and the indexes, catalogs and counters of `tables`, are collections.

The rustdoc describes each class, its stored form and what each call costs. `docs/client/collections.md` describes the library for its users. This file keeps the decisions, the rules for changing the library, and the traps.

## Terms

- A *collection* is one record, read as a sequence of elements through one of the classes.
- A *descriptor* is the value that names a collection. It holds the record's key and, for some classes, a collation or an entry limit. It holds no data and no transaction.
- In a *fixed-width* collection, every element takes the same number of bytes, and is called a *slot*. In a *delimited* collection, an element is called an *entry*. It may have any length, and one byte of `0xFF` ends it.
- The *core* classes are `FixedList` and `DelimitedList`. Every other class but `Sequence` is a *wrapper*, which holds a core and adds an order or an entry format.
- A *collation* is a comparison of two strings.
- `Snapshot` and `Edit` are the traits for what can be read and what can be edited. A transaction is both, and a view is only a `Snapshot`. `.claude/rules/engine.md` describes them.
- `named` is the reference model (`.claude/rules/model.md`). A `PLAIN` partition is one for tests, which takes only commits built on the last one.
- An *explicit append* is one that a model may merge with other clients' appends (`.claude/rules/engine.md`).

## Where the design is

The plan `docs/collections-plan.md` is built. Its Implementation notes say where the code departs from it.

| Part | Section |
| --- | --- |
| What was decided, and how a call reads and edits | 2 and 4 |
| The fixed-width classes | 5 and 6 |
| The delimited classes, and the proof of their search | 7 and 8 |
| An index of strings made of two collections | 10 |
| What the library does not do | 12 |

`docs/data-model-plan.md`, section 15, made the calls work in a merge function too.

## Decided with the user

- **No call takes time that grows with the length of the collection.** Iterators are the exception, and cost what they return. For this reason `AppendLog` has no `compact`. A caller that wants it calls `Edit::compact` on the record's key.
- **The library knows nothing about other transactions.** Whether two edits of one collection merge or conflict is up to the partition's type.
- Several collections can be used at once in one transaction. A descriptor therefore borrows nothing, and every call is given the transaction or the view.
- The caller chooses every record key. The library never makes one.
- **A record holds its elements and nothing else.** It has no header, so nothing stored says which class, element type, collation or limit it was made with.
- A list keeps duplicates, and a set refuses them. In a set of strings, a duplicate is a string that the collation calls equal.
- Strings have no count and no access by position. A caller that needs these keeps the strings in a map, with a number as the key. Beside it, a list holds those numbers in the order of the strings.
- The entry limit is checked only when an entry is put in. It is not stored and can change at any time, because a search gives the right answer without it. A search does read whole entries, so its cost has a limit only if every insert kept one.
- `FixedList::push` is an ordinary insert, and `AppendLog::append` is an explicit append. In a `named` partition, a `push` conflicts with another client's edit of the list, and two appends merge.

## Rules for changing the library

- **Use only the public calls of `magoidb::engine`.** The library is a client of the database, so it uses nothing that is `pub(crate)` and nothing below `engine`. The tests are the exception.
- **Take `&impl Snapshot` to read and `&mut impl Edit` to edit.** A read then works on a transaction, on a model's handle, on a view and in a merge function. An edit works on all of these but a view. The iterators name the snapshot's block store in their type for the same reason.
- **Read through `codec::Reader`, and edit through `codec::edit`.** The length that an edit needs first comes from `edit::len`. In tests these count what each call opens, reads and edits. A call that goes past them is missing from the tests of cost.
- Check a length before reading, so that a damaged record gives `Malformed` and not an unexpected end of file. `Reader` refuses to read past the length that it opened with.
- **Give a comparator only to calls that read.** It can then borrow the same transaction and read other records. To insert in an order of the caller's own takes two calls, `search_by` and then `insert_at`.
- Make every check before the first edit. A map of strings replaces a value by a delete and an insert, and a refusal between the two would lose the key.
- A delimited call that is given an offset must pass it to `check_start`, which refuses one inside an entry.
- A call on fixed-width elements must use `FixedList::W` or `encode`. Both make an element type of width 0 fail to compile. A call without them would accept such a type and store nothing.
- Search once in each call. `SortedMap::range` is the exception, since it has two ends to find. `bound` also returns how the element at the answer compared, so no wrapper reads it again. The helpers marked `pub(super)` edit at a place that was already searched for.
- Do not put a derived `Clone` or `Copy` on a descriptor with an element type. It would require the element type to have them too.
- The library's own element types are stored so that the order of the bytes is the order of the values. A caller's type need not be, because a search compares decoded values.
- **No byte inside a delimited entry may be `0xFF`.** UTF-8 never holds `0xFF` or `0xFE`, so strings need no escaping. `StringStringMap` puts `0xFE` between a key and its value. The number that is the key in a `FixedKeyStringMap` could hold `0xFF`, so it is stored with seven bits in each byte.

## Traps

- **A record opened as the wrong class, element type or collation gives wrong answers, often without an error.** Only a length or an entry that cannot be right is `Malformed`.
- Nothing checks the order of the elements. A comparator that disagrees with it, or an insert at the wrong place, makes later searches wrong.
- An empty collection is a missing record. Nothing tells it from one that was never made.
- An index or an offset is good only until the next edit of the collection.
- `SortedList`, `SortedSet` and `SortedMap` use the order of the element type. A list in any other order must be a `FixedList`, because their searches would give wrong answers on it.
- `AppendLog::append` reads nothing, so it does not notice a damaged record. The next read does.
- `DEFAULT_MAX_ENTRY_LEN` is also the longest row of a table (`tables::MAX_ROW`). A change to it changes the table model.
- `FixedList::range_rev` is there for the SQL layer, which reads an index from last to first for `DESC`. No other class reads backwards.

## Tests

They are in `src/collections/tests/`, and each file's first comment says what it covers. Most run on a simulated cluster with very small leaves and branches, so that a collection of a few elements already spans several of them.

- **Every class has a model test.** It makes random calls and compares the collection with one of the standard library after each call, and again after the commit. `support::run` does this for a type that implements `support::Model`, and most model tests call it once on a `named` partition and once on a `PLAIN` one. The test of `FixedList` has a loop of its own.
- **Every class but `Sequence` has tests of what its calls cost.** These take the counts from `codec::counter`. The counts cover the library's own calls and not the blocks that the tree reads.
- `merge.rs` runs collections through `model::Merge`, as a merge function would, on trees built by hand. `together.rs` runs several in one transaction, and two clients on one partition. Its batch test prints how long the calls took.
- `shapes.rs` compiles the index of strings for any connector. It guards the signatures: the comparator must be able to borrow the transaction that is searched.

## Where things are

- `codec.rs`: how elements and 7-bit keys are stored, the reader, the edits and the counter.
- `fixed_list.rs`: `FixedList` and its search and iterator.
- `sorted.rs`: `SortedList`, `SortedSet` and `SortedMap`.
- `queue.rs`: `Queue`, `AppendLog` and `Sequence`.
- `delimited.rs`: `DelimitedList` and its search and iterator.
- `strings.rs`: collations, and the four classes of strings.
- `error.rs`: the error type.
