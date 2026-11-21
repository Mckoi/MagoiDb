# The table model: design plan

This is a plan for a second data model in the library: `tables`, the foundation of a
relational database. It stores tables of typed rows, with a schema, indexes and key
constraints, and merges commits made at the same time by replaying what each did on
the head. It is built on the model library (`db::model`) and the collections
(`db::collections`), and changes nothing below them.

```text
[Application] -> [tables] -> [collections] -> [Tree transaction (magoi)] -> [B-tree]
```

It does not plan SQL, a query planner, joins or expressions. Those sit above this
model and use its calls.

Decisions that came from you are marked **(decided)**. Everything else was my choice,
and the ones that matter are listed in
[Assumptions to confirm](#assumptions-to-confirm). You answered them all on 21
November 2026, and each is marked **(agreed)** where the plan states it. Every name in
this plan was my choice, and you accepted them.

**Status:** written on 21 November 2026, against `52ea889` (with `docs/handoff.md`
modified in the working tree), from a design discussion with you the same day. Built
the same day, all eight steps, the tidy-up included; from step 4's numbers you decided
to keep the cache of probed rows and not to build the third form of index. The
Implementation notes give each step's report. Every assumption is answered, the same day: eleven accepted as written, the
fourth changed in one point (an index on a number may refuse its prefix), and the
ninth accepted after you weighed the other choice
([Assumptions to confirm](#assumptions-to-confirm)). Section 17 says which statements
about the code I checked and which I did not. Revised the same day, at your word: a
second form of index, with a prefix of the value in each slot, is measured in step 4
beside the first (section 8). You then decided which indexes have it: those on
INTEGER, REAL and BOOLEAN columns unless the index refuses it, and those on strings
only where the index asks.

Twelve things are easy to miss:

- **The row stamp is a count of writes, not a commit index.** You approved a stamp
  that holds the index of the commit that last wrote the row. Working it through, I
  found that form needs every row of a merged commit written again, and a special case
  for no-op entries. A count that the transaction logs as it saw it needs neither.
  This departs from what you first approved, and you accepted it as assumption 1
  **(agreed)** (section 7).
- **The row is the unit of conflict.** Two transactions that change different columns
  of one row: the second gets a serialization failure (section 10).
- **Every change to a row writes its entry again with a higher version**, a change to
  a large value alone included. The whole-table path of the merge is safe only because
  of it (section 7).
- **A changed row that is changed back still conflicts** **(decided)**. The version
  moved (section 7).
- **The log is the set of rows a transaction touched, written at commit.** It is not
  a list of calls in the order they were made (section 9).
- **There is no write set.** Every key a commit edits is covered by a log entry, and
  the handle checks that before it commits (section 9, "Coverage").
- **A constraint is checked at each call on the client, and on the final state in the
  merge.** The merge removes every old index entry of a table before it inserts any
  new one, so a transaction that swaps two unique values is not refused there
  (section 10).
- **Every probe of an index reads a row, and a row is found by a search.** One index
  search of a million rows is about 540 small reads. An index on an INTEGER, REAL or
  BOOLEAN column keeps the value in each slot and reads no row, unless its definition
  refuses the prefix; an index on a string reads one at every comparison unless it
  asks for a prefix. Build step 4 measures them on the second machine, and is a gate
  (sections 8 and 15).
- **A collation's order must never change once an index uses it.** The merge runs the
  comparisons again on the partition server, from the collation's name (section 5).
- **A table's schema changing, or the table going, is a serialization failure for
  every transaction open on it.** Creating and dropping tables merge only when nobody
  else changed the catalog (section 10).
- **Row ids come from a lease, which is a commit of its own.** Ids left in a client's
  cache are never used (section 6).
- **A commit can end a third way.** A transaction too large to replay in 30 seconds
  cannot be merged, and ends in doubt (section 11).

## 1. Terms

| Term | Meaning |
| --- | --- |
| **Table** | A named set of rows with one schema. It has a table id, which is never used again. |
| **Schema** | A table's columns, indexes and constraints. One record a table. |
| **Catalog** | The record that maps table names to table ids. |
| **Row** | One value for each column of a table. It has a row id. |
| **Row id** | A `u64`, unique in its table, never used again, never changed. |
| **Version**, **stamp** | A `u32` in each stored row: how many transactions have written the row. |
| **Rows record** | The one record that holds a table's rows, in row id order. |
| **Index** | A record of row ids, in the order of the rows' values in the index's columns. |
| **Large value** | A TEXT or BLOB value kept in a record of its own, not in the row. |
| **Lease** | A run of row ids a client took from a table's sequence, in a commit of its own. |
| **Row entry** | A log entry: one row this transaction inserted, updated or deleted, with the version it saw. |
| **Serialization failure** | A rejection that running the transaction again can cure. |
| **Constraint violation** | A rejection that running it again gives again. |
| **Whole-table path** | The merge taking a table's records from the proposal as they are, when the head left the table alone. |

## 2. What was decided

From your messages of 21 November 2026:

- **What it must do** **(decided)**: tables with a column schema, each column named
  and typed; a COLLATE definition on TEXT columns; optional index definitions and key
  constraints (primary and secondary); a unique row id for each row, which indexes use
  to define order.
- **Rows are capped, large values go out** **(decided)**: a stored row has a size
  limit, and a column value too large for it is kept in a record of its own, which the
  row refers to.
- **In the library** **(decided)**: a second type beside `named`.
- **Commits merge by replay** **(decided)**. A commit fails only on a constraint
  violation or a serialization failure.
- **Snapshot isolation** **(decided)**. Reads are not checked, so write skew is
  possible. You accepted that as a limit.
- **Row ids are leased and cached by the client** **(decided)**.
- **A stamp in the row, not a comparison of bytes** **(decided)**: whether another
  commit changed a row is read from a stamp stored with the row, on the head. A row
  changed and changed back is a conflict.
- **Index slots** **(decided)**: an index on an INTEGER, REAL or BOOLEAN column
  keeps a prefix of the value in each slot, and an index on a string does so only
  where it asks, because strings often share their first bytes (section 8). Answering
  assumption 4, you added that an index on a number may refuse its prefix.
- **Changes to the catalog at the same time conflict** **(decided)**, in your words:
  "Schema mutations likely will never happen concurrently - only one admin client
  will make changes to the DB, so a Conflict being raised on concurrency schema
  changes would actually be desirable" (section 10).
- **Row or column layout is open.** You said some tables would suit records of rows
  and others records of columns. This plan makes the layout a property of the table
  and builds rows first (section 4).

## 3. What the tree makes cheap and dear

Three facts of the layers below decide the design.

- **A record is the unit of conflict** in the library's record-level merge. Anything
  packed in one record conflicts as a whole unless the merge replays the operations.
- **A record is the unit of storage.** A leaf holds one record's bytes (a bottom
  entry of a branch names one key), so a row kept as a record of its own costs a block
  and a 40-byte branch entry, and a scan reads a block for each row.
- **A large record is cheap to edit.** An insert or delete anywhere in a record costs
  a walk to that place, and whole records and suffixes are taken from another version
  by graft, with no leaf read.

So this plan packs rows into large records, which the tree is good at, and pays for
it with a merge that replays.

## 4. The layout

### Keys

A key is 128 bits: `[table u32][kind u8][part u24][low u64]`, the table id in the top
bits. So all of a table's records are next to each other in key order, and
`keys(range)` over one table id walks exactly that table.

| Kind | Record | `part` | `low` |
| --- | --- | --- | --- |
| 0 | The schema | 0 | 0 |
| 1 | The row id sequence | 0 | 0 |
| 2 | The rows record | 0 | 0 |
| 3 | An index | the index id | 0 |
| 4 | A large value | the column id | the row id |

- Table ids run from 1 to `u32::MAX - 1`. The system keys are inside table
  `u32::MAX`, which is never issued.
- Column ids and index ids are `u16`, given out by the schema and never used again in
  that table, so that a later change of schema cannot make one mean two things.
- The model's own records are at system keys: `STAMP` (`u128::MAX`), `LOG` (`- 1`),
  `CATALOG` (`- 2`) and `TABLE_IDS` (`- 3`).

### Layout is a property of the table

The schema names the table's layout. Only one is built: `Rows` **(agreed)**. The code that stores
and finds rows sits behind one internal interface (get, put, remove and scan a row,
over `Snapshot` and `Edit`), and the handle and the merge call nothing else. Because
the merge is logical (it replays rows, not byte edits), a second layout changes
neither. Section 16 sketches the column layout.

### The rows record

One record a table **(agreed)**: a `DelimitedList` of row entries in row id order.

```text
entry  = [row id: 10 bytes, seven bits to a byte][escaped body] 0xFF
body   = [version u32][null bits][values of the columns that are not null]
```

- **The row id** is encoded as `collections`' `SevenBitKey` does a `u64`, so that it
  holds no `0xFF` and sorts as bytes.
- **The body is escaped** so that it holds no `0xFF`: `0xFE` is written `0xFE 0x00`
  and `0xFF` is written `0xFE 0x01`. UTF-8 holds neither byte, so text costs nothing.
- **The version** starts at 1 (section 7).
- **Null bits**: one bit a column, in column order. So NULL and an empty string are
  different.
- **Values**, in column order. The five types are **(agreed)**:

| Type | Stored as |
| --- | --- |
| INTEGER (`i64`) | zigzag, then seven bits to a byte: 1 to 10 bytes |
| REAL (`f64`) | its 8 bytes |
| BOOLEAN | 1 byte |
| TEXT, BLOB | a length plus one, seven bits to a byte, then the bytes; 0 means the value is large |

Nothing here needs byte order to be value order: indexes compare decoded values
(section 8).

- **The row cap** **(agreed)** is `MAX_ROW`, 1,024 bytes for an entry without its `0xFF`, which is
  `DelimitedList`'s default entry limit, so a search's reads stay small.
- **Finding a row** is `DelimitedList::search_by` on the row id: at most
  `floor(log2(b)) + 1` turns for a record of `b` bytes, each reading one entry.
- **An empty table** has no rows record. A table exists if its schema record does.

### Large values

- A TEXT or BLOB value over `INLINE_MAX` (255 bytes **(agreed)**) is always stored large. If the
  row is still over `MAX_ROW`, its longest inline values are stored large too, until
  it fits. A row that does not fit with every TEXT and BLOB value large is refused
  (`RowTooLong`).
- A large value is the record at `(table, 4, column id, row id)`, holding the value's
  bytes and nothing else. The key is derived, so the row holds only the mark that the
  value is large, and nothing is allocated.
- An empty value is never large, so a large value's record always exists.
- Writing, replacing or removing a large value writes its row's entry again with a
  higher version, even when no other column changed (section 7).
- It is read through a `Record`, at any offset, without loading it. In this plan it is
  written from bytes in memory; a streaming writer is left for later.

## 5. The schema and the catalog

- **The catalog** (`CATALOG`) is a `DelimitedList` of `name 0xFE id` entries in the
  byte order of the names, the id seven bits to a byte. A table name is UTF-8, 1 to
  255 bytes.
- **Table ids** come from a `Sequence` at `TABLE_IDS`.
- **A table's schema** is one record, read whole: the name, the layout, the next
  column id and index id, the columns and the indexes.

| A column has | |
| --- | --- |
| An id and a name | The name is unique in the table. |
| A type | INTEGER, REAL, TEXT, BLOB or BOOLEAN. |
| A collation name | TEXT only. |
| Nullable or not | |

| An index has | |
| --- | --- |
| An id and a name | |
| Its columns, in order | One or more. |
| Unique or not | |
| Primary or not | At most one a table. A primary index is unique and its columns are not nullable. |
| Its slots | Each with a prefix of the value when the first column is INTEGER, REAL or BOOLEAN, unless the definition refuses it. Row ids alone for TEXT and BLOB, unless the definition asks for a prefix (section 8). |

A "secondary key" is an index that is not primary, unique or not.

**Collations.** A schema stores a collation's name. The code is found by name in a
set the application supplies, `tables::Collations`, which has `"binary"` (`Bytewise`)
and `"nocase"` (`AsciiCaseInsensitive`) to begin with.

- The client needs the set to keep its indexes in order. The partition servers need
  the same set, because the merge runs the comparisons again:
  `tables::register_with(&mut registry, collations)` registers the type with a set,
  and `model::registry()` registers it with the two above.
- `create_table` refuses a collation name the set does not have.
- A collation's order must never change once an index uses it. Nothing can check
  this. An index sorted under one order and searched under another gives wrong
  answers and takes inserts at the wrong place.
- A merge that needs a collation its server does not have rejects the commit as a
  violation with no detail.

**Changing a schema** is not in this plan **(agreed)**: no column added or removed, and no index
added to a table that exists. Indexes are declared when the table is created
(section 16).

## 6. Row ids and leases

Each table has a `Sequence` at `(table, 1)`: the last row id leased. A client takes
ids from it in runs.

- **A lease is a commit of its own**, holding one log entry, `Lease(table, n)`, an
  action relative to whatever the sequence holds: add `n`. So two clients leasing at
  once both go through, and the merge gives the second the run after the first's.
- **The client reads its run from the head its commit returned**: the sequence there
  holds `v`, and the run is `v - n + 1` to `v`.
- **The cache** belongs to a `tables::Db`, the handle on one partition, and is shared
  by its clones. An insert takes the next id of its table from the cache, and leases
  another run when the cache is empty, inside the insert call. `n` is 256 by default
  **(agreed)**.
- **Ids are unique, never used again and roughly increasing.** They are not dense, and
  not in commit order: ids left in a cache when its process stops, or taken by a
  transaction that was dropped, are never used.
- **A lease commit that ends in doubt** is left, and another is made. Unlike other
  commits it is safe to make again: at worst a run is wasted.
- **A lease taken during a transaction moves the head under it.** The lease is an
  entry of its own, so the transaction's base is no longer the head, and its commit
  is merged, never accepted. The merge is cheap when nobody else wrote the table: the
  lease touched only the sequence, so the table goes by the whole-table path
  (section 10). `Db::reserve_ids(table, n)` fills the cache ahead of time, for a
  caller that wants its commit accepted on the head.
- **A table created in the same transaction has no lease.** Nobody else can see the
  table, and a lease commit would be for a table the head does not have. Its inserts
  take ids from the table's sequence inside the transaction, and the merge takes that
  sequence record with the table's schema. Once the table is committed, every client
  leases.

Why not a sequence read inside the inserting transaction: every inserter would write
the same record, and the merge would have to give out new ids and rewrite every row
that used the old ones.

## 7. The row stamp

Each stored row carries a version, a `u32`:

- An insert writes version 1.
- The first time a transaction updates or deletes a row, it notes the version it
  read, which is the version in its base. An update writes the row with that version
  plus one. Later changes to the same row in the same transaction do not raise it
  again.
- At commit, the log holds one row entry for each row touched, with the version
  seen: `Row { table, row, seen }`, where `seen` is none for a row the transaction
  inserted.
- In the merge, the row on the head must have exactly the version seen, or be absent
  if the transaction inserted it. Anything else is a serialization failure. The check
  reads the head's row, which the replay has to find anyway. It reads nothing of the
  base.

Why this is enough: a version only goes up, by one for each transaction that writes
the row, and a row id is never used again. So the head's row has the version the
transaction saw if and only if no commit wrote that row between the base and the
head. A row changed and changed back has a version two higher, and conflicts
**(decided)**.

**The rule everything rests on:** every change to a row's content writes its entry
again with a higher version. That includes a change to a large value alone, where the
entry's other bytes stay the same. An index record changes only when a row of its
table does. So if the head left a table's rows record as it was in the base, it left
the table's indexes and large values too, and the merge may take all of them from the
proposal whole. The handle is the only code that writes these records (the commit
stamp refuses any other, section 9), so the rule is kept in one place.

**The form you approved, and why this departs from it.** You approved a stamp holding
the index of the commit that last wrote the row, checked as "later than the
transaction's base". I told you a table the head left untouched could still be taken
whole under it. That was wrong, and so I changed the form. On 21 November 2026 you
accepted the version form **(agreed)**, knowing it no longer says which commit wrote
a row:

| | Commit index in the row | Version in the row, seen version in the log |
| --- | --- | --- |
| A merged commit | Lands later than the index its client wrote, so the merge must write every row of the commit again with the real index. No table can be taken whole. | Nothing is written again: a version does not depend on where the commit lands. |
| A no-op entry between the base and the head | The commit is accepted at its base's index plus two, with rows stamped plus one, and a later transaction can overwrite it unseen. The merge would have to accept only when the two indexes are equal. | No special case. |
| Cost | 8 bytes a row | 4 bytes a row, and 4 in each row entry of the log |
| Says which commit wrote a row | Yes | No |

With the version form, the two things I raised earlier no longer matter: the merge
accepts whenever the base has the head's root, as `named` does, and nothing depends
on which index an entry lands at.

## 8. Indexes and constraints

An index is one record at `(table, 3, index id)`: a `FixedList` of slots, one for
each row, in the order of the rows' values in the index's columns, and then by row
id. A slot is a row id, and in some indexes a prefix of the row's value before it
("Three forms of index", below). It is the composed index of
`docs/client/collections.md` section 7, with rows in place of strings.

- **The comparator reads the rows**, unless a prefix settles the comparison. To
  compare a slot with a key, it finds that slot's row and decodes the index's
  columns. A large value in one of them is read from its record.
- **Order of values:** NULL first; INTEGER and REAL as numbers (REAL by
  `f64::total_cmp`); BOOLEAN false first; TEXT by the column's collation; BLOB as
  bytes. Rows equal in every column are in row id order, so every row has one place.
- **The order of edits matters**, as in the guide: a row's id is taken out of an
  index while the row still holds its old values, and put in after the row holds the
  new ones. The code that does it is written once over `Edit`, and run by the handle
  and by the merge.
- **Unique**: before a row id goes in, a search on the columns alone must find no
  other row. A key with a NULL in it is equal to no other, so several rows may hold
  NULL in a unique column, as in SQL **(agreed)**. A primary index's columns are not
  nullable.
- **NOT NULL and types** are checked by the handle when a row is written. The merge
  does not check them again: it trusts the rows a handle wrote.
- **Reads:** rows in index order from a key or between two keys, the count
  (`FixedList::len`) and the row id at a position.

**What a probe costs** in an index with no prefix. A search of an index of `n` rows
makes at most `ceil(log2(n + 1))` comparisons. Each reads a row, which is a search of
the rows
record: at most `floor(log2(b)) + 1` turns for `b` bytes. For a million rows of 100
bytes that is 20 comparisons of 27 turns: about 540 small reads for one search. An
insert into a table with two unique indexes makes four searches; an update of an
indexed column makes two for each index. On the client that is the price of a write.
In the merge it is paid on the partition's one worker, while every other commit
waits, but only for tables the head changed (section 10). Build step 4 measures it
before the merge is built.

### Three forms of index

The first two are built, in step 3, and which one an index has follows from its
first column **(decided)**: an index on an INTEGER, REAL or BOOLEAN column carries a
prefix unless its definition refuses it, and an index on a TEXT or BLOB column
carries one only if its definition asks. You
said that indexed strings often share their first bytes, as ids like `U0000000001`
do, and a prefix of those tells nothing apart. Step 4 measures both (assumption 4).

**Row ids only.** As above: a slot is a row id, and every comparison reads a row.

**A prefix of the value in each slot** (added on 21 November 2026, at your word). A
slot is `[prefix: 8 bytes][row id u64]`, 16 bytes, still a fixed-width list. A
comparison looks at the prefix first, and reads the row only when the prefixes are
equal.

- **Which indexes have one** **(decided)**:

| The index's first column | Its slots |
| --- | --- |
| INTEGER, REAL, BOOLEAN | A prefix, unless the index's definition refuses it **(decided)**. It is the whole value, so it always decides. |
| TEXT | Row ids alone, unless the index's definition asks for a prefix. |
| BLOB | As TEXT **(agreed)**. You said "strings"; treating BLOB the same was my reading. |

- **Refusing a prefix** (your answer to assumption 4; the plan first gave no way to):
  an index on an INTEGER, REAL or BOOLEAN column may be declared with row ids alone,
  `Index::new(..).without_prefix()`. Its slots are 8 bytes, and every comparison
  reads a row. The call's name is mine.

- **The schema stores which**, so the merge and every client read an index the same
  way. It is settled when the index is created and does not change.
- **Where it gives nothing:** values that agree in their first 8 bytes all have the
  same prefix. Every comparison then reads a row, as without a prefix, and each slot
  is 8 bytes larger for nothing. Text with a common lead (`U0000000001`,
  `U0000000002`) is the case. Such an index should not ask for one.
- **The rule a prefix keeps:** if one row's prefix is below another's as bytes, the
  row's value is below the other's in the index's order. Equal prefixes say nothing,
  and the rows decide. So a prefix may be coarse, and all zeros is always a legal one.
- **The prefix is of the index's first column:**

| Type | Prefix | Row read |
| --- | --- | --- |
| INTEGER | The value, big-endian with the sign bit flipped | Only when both prefixes are all zeros (below) |
| REAL | The value's bits, changed so that byte order is `total_cmp`'s order | The same |
| BOOLEAN | The value | The same |
| BLOB | Its first 8 bytes | When the first 8 bytes are equal |
| TEXT | What the collation gives, if it can | When the prefixes are equal, and always for a collation that gives none |

- **A collation's prefix.** `"binary"` gives the string's first 8 bytes, and
  `"nocase"` the first 8 bytes in lower case. A collation the application supplies may
  come with a function that makes a prefix, or without one, in which case its indexes
  read a row at every comparison, as the first form does. The function is held by
  `tables::Collations` beside the collation, so `collections::Collation` does not
  change.
- **For INTEGER, REAL and BOOLEAN the prefix is the whole value.** In an index of one
  such column, equal prefixes mean equal values, and the row ids in the two slots
  decide, with no row read. So an index of many equal values (a status column) costs
  no more than one of distinct values.
- **A NULL's prefix is all zeros**, which is also one value's prefix (the lowest
  INTEGER, for one). That is the one case in which those types read rows: when both
  prefixes are all zeros, the rows decide, and put the NULL first.
- **An index of several columns** has the prefix of its first column only. Rows equal
  in it are read.
- **The prefix is made from the row**, by the handle and again by the merge when it
  puts a row id in. It is never taken from the client's index record in the four
  passes.
- **A prefix function must never change** once an index uses it, as a collation's
  order must not.

**Entries that carry the values**, in a `DelimitedList`, with the row id. I told you
that form needs an encoding whose byte order is value order for each collation. That
was wrong: `DelimitedList::search_by` gives the comparator the entry's bytes, so it
can decode the values and use the collation.

| | Row ids only | A prefix in each slot | Entries that carry the values |
| --- | --- | --- | --- |
| A probe | Reads a row | Reads a row only when prefixes are equal | Reads the entry alone |
| Size of an entry | 8 bytes | 16 bytes | The values again, and 10 bytes |
| A value of any size | Yes | Yes | Needs a limit, or large values left out of indexes |
| Count, and access by position | Yes | Yes | No: a delimited record has neither |
| A read answered from the index alone | No | For INTEGER, REAL and BOOLEAN first columns | Yes |
| What it asks of a collation | Its order | Its order, and a prefix if it has one | Its order |

**A cache of probed rows**, which needs no change of format and helps the first two
forms: every search of an index probes the same slots first (the middle, then the
quarter points), so a small map from row id to the row's values in the index's
columns, kept for one transaction or one merge and cleared of a row when it is
written, saves the reads those comparisons repeat. Step 4 measures with and without
it.

## 9. The handle and the log

### The calls

```rust
use db::model::tables::{self, Column, Index, TableDef, Type, Value};

let db = tables::Db::new(&partition)?;            // refuses another type; holds the id cache

let mut tx = db.begin()?;
let users = tx.create_table(&TableDef {
    name: "users",
    columns: &[
        Column::new("id", Type::Integer).not_null(),
        Column::new("name", Type::Text).collate("nocase"),
        Column::new("photo", Type::Blob),
    ],
    indexes: &[
        Index::primary("pk", &["id"]),                    // INTEGER: its slots hold the value
        Index::new("by_name", &["name"]).with_prefix(),   // TEXT: a prefix only when asked
    ],
})?;
let row = tx.insert(&users, &[Value::Integer(7), Value::text("Ann"), Value::Null])?;
tx.update(&users, row, &[("name", Value::text("Anne"))])?;
tx.commit()?;

let view = db.view()?;
let users = view.table("users")?.expect("made above");
let ann = view.get(&users, row)?;                              // the row's values
let found = view.index_from(&users, "by_name", &[Value::text("anne")])?;   // row ids, in order
```

| Call | What it does |
| --- | --- |
| `Db::new`, `Db::with_collations` | A handle on a `tables` partition. Cheap to clone; clones share the id cache. |
| `Db::begin`, `Db::view`, `Db::view_at` | A transaction on the head, or a view of one entry. |
| `Db::reserve_ids(table, n)` | Leases row ids into the cache now, in a commit of its own (section 6). |
| `create_table`, `drop_table` | Refused if the name exists, or does not. |
| `table(name)`, `tables()` | A table's handle (its id and schema), and the names. |
| `insert`, `update`, `delete` | One row. Each checks types, NOT NULL and uniqueness against the transaction's own tree before it changes anything, and a refusal changes nothing. |
| `get`, `rows(from)` | A row by id, and the rows in row id order. |
| `index_from`, `index_range`, `index_len`, `index_at` | Row ids in an index's order, from a key or between two; the count; the id at a position. |
| `large(table, row, column)` | A `Record` on a large value. |
| `commit` | Writes the log and the stamp, and commits. |

- A call that fails part way (a block could not be read or written) may leave a row
  written and its index entries not. The handle then refuses to commit
  (`Error::Interrupted`), as `named`'s does.
- A view has the reads only.
- `tables::Error` travels inside `magoi::Error::Model`, and `tables::Error::of` finds
  it, as `named::Error::of` does.

### The log

At commit, the handle writes the log from what it kept in memory. The entries, in
this order:

| Entry | Written for | An action or an assertion |
| --- | --- | --- |
| `Lease(table, n)` | A lease commit, alone | Action: add `n` to the sequence |
| `Create(table, name)` | Each table created, in the order made | Action |
| `Drop(table, name)` | Each table dropped | Action |
| `Table(table)` | Each table with a row entry, before its rows | Assertion: the schema is as the transaction saw it |
| `Row { table, row, seen }` | Each row touched, in row id order | Action: the row becomes what the proposal has, or goes |
| `Large(table, column, row)` | Each large value's record written or removed | Action: the record becomes what the proposal has |

- A row inserted and deleted in one transaction leaves no entry. A row of a table the
  transaction dropped leaves none: `Drop` covers it.
- A row entry does not hold the row **(agreed)**. The merge reads it from the
  proposal.
- A `Large` entry always has a row entry for its row.
- The log is kept as it is in the merged entry, so each entry of the commit log says
  which rows its commit wrote.

### The commit stamp

As in `named`: each commit puts its base's index at `STAMP`, and the merge refuses a
proposal whose stamp is not its base's, on the head and off it. A bare tree
transaction writes no log of its own and would carry its base's, so this is what
keeps the handle the only writer.

### Coverage

Off the head, a key the merge does not handle is dropped without an error. With no
write set, the log has to account for every key:

| Key | Edited when | In the merge |
| --- | --- | --- |
| `STAMP` | Every commit | Taken from the proposal |
| `LOG` | Every commit | Stored by `replay` |
| `CATALOG`, `TABLE_IDS` | `Create`, `Drop` | Taken, once the head is found to have left them alone |
| A schema | `Create`, `Drop` | Taken with the catalog |
| A row id sequence | `Lease` | Made again: the head's value plus `n` |
| The row id sequence of a table the commit created | `Create`, when the transaction inserted into the table | Taken with the schema |
| A rows record | Row entries | Taken whole, or each row entry replayed |
| An index | Row entries | Taken whole with the rows record, or kept in order by the replay |
| A large value | Its `Large` entry | Taken, once its row has passed |
| Every key of a dropped table | `Drop` | Removed, by walking the table's key range |

At commit the handle works out, from the log it is about to write, the set of keys
those entries cover, and refuses to commit (`Error::Uncovered`) if `Tx::edits()` lists
a key outside it. That turns a silent drop into an error on the client.

## 10. The merge

1. **The stamp.** A proposal whose `STAMP` is not its base's index is a violation
   with no detail.
2. **On the head: `Accept`.** The client's checks ran against the same tree.
3. **Replay the log**, in order:
   - `Lease`: the table's schema must be on the merged tree, or it is a serialization
     failure. Add `n` to the sequence there.
   - `Create`: `CATALOG` and `TABLE_IDS` must be as in the base, or it is a
     serialization failure. Take both, the new table's schema and its row id
     sequence (which the proposal has only if the transaction inserted into it).
   - `Drop`: the same, and the table's schema and rows record must be as in the base.
     Take the catalog and the sequence of ids, and remove every key of the table.
   - `Table`: the schema must be as in the base (`unchanged`), or it is a
     serialization failure. A dropped table fails this too.
   - `Row` and `Large`: gathered by table, for step 4.
4. **Each table with row entries**:
   - **If the head left its rows record as in the base** (the whole-table path): take
     the rows record, every index of the schema and every `Large` key from the
     proposal. No row is read.
   - **Otherwise**, four passes over the table's row entries:
     1. *Check.* Find each row on the merged tree. Its version must be the one seen,
        or it must be absent for an insert. If not: serialization failure, with the
        table and the row.
     2. *Take out.* For each row that was there, remove its id from every index. The
        rows still hold their old values, which the comparator reads.
     3. *Write.* Read each row from the proposal and put it in the merged rows
        record, or remove it. Take each `Large` key.
     4. *Put in.* For each row that is there now, insert its id in every index. A
        unique index that already holds another row with the same key is a constraint
        violation, with the table, the index and the row.
5. **Take the stamp**, and answer `Merge`.

- **Different rows of one table merge.** So do inserts, and an insert beside
  another's update.
- **The same row conflicts**, whichever columns each changed. The first to commit
  wins.
- **Uniqueness is checked on the head**, between this commit's rows and everyone
  else's. It is checked on the final state: pass 2 removes every old entry before
  pass 4 inserts any new one, so swapping two unique values in one transaction, or
  deleting a row and inserting another with its key, passes the merge. The handle
  checks at each call, so the application makes those changes in an order that never
  breaks the constraint part way **(agreed)**.
- **Every change to the catalog conflicts with every other** **(decided)**. You
  weighed letting creates of different names merge, then a conflict only where two
  creates clash on a table id, and chose this. Two creates at once take the same
  table id from their base, so the rule also keeps table ids unique, with no lease.
  A create of a name the head already has is a serialization failure; run again,
  `create_table` refuses it at the call.
- **An index whose columns a row's change did not touch** need not be edited for that
  row. The build may skip it; the passes above are what must be true.
- **The schema is read from the head**, which the `Table` assertion says is the
  transaction's. The function keeps nothing between commits in this plan.
- **A rejection after edits is harmless**: the worker throws the tree's changes away.

### What two clients see

Both begin from the same head. A commits first, then B.

| A does | B does | B's commit |
| --- | --- | --- |
| Inserts into `t` | Inserts into `t` | Merged |
| Inserts into `t` | Inserts into `u` | Merged, by the whole-table path |
| Updates row 1 of `t` | Updates row 2 of `t` | Merged |
| Updates row 1 | Updates row 1, another column | Serialization failure, row 1 |
| Updates row 1, then back again in a later commit | Updates row 1 | Serialization failure, row 1 |
| Replaces row 1's large value | Updates row 1 | Serialization failure, row 1 |
| Deletes row 1 | Updates row 1 | Serialization failure, row 1 |
| Inserts a row with unique key `k` | Inserts a row with unique key `k` | Constraint violation, the index and B's row |
| Deletes the row with key `k` | Inserts a row with key `k` | Refused at B's `insert`, before any commit: B's base still has A's row |
| Updates row 1 | Only reads row 1, updates row 2 | Merged. Reads are not checked |
| Leases ids of `t` | Leases ids of `t` | Merged. B's run follows A's |
| Creates table `x` | Creates table `y` | Serialization failure. Run again, it goes through |
| Creates table `x` | Inserts into `t` | Merged |
| Inserts into `t` | Creates table `x` and inserts into it | Merged. `x`'s row ids came from its own sequence, with no lease |
| Nothing | Inserts into `t`, leasing ids part way | Merged, by the whole-table path: B's own lease moved the head |
| Drops `t` | Inserts into `t` | Serialization failure, table `t` |
| Inserts into `t` | Drops `t` | Serialization failure, table `t` |

## 11. What a commit can end as

| Answer | When | What the client does |
| --- | --- | --- |
| Added | Everything else | Nothing |
| Serialization failure | A row it updated or deleted was written by another commit; a table it wrote changed schema or was dropped; it created or dropped a table while another commit did | Runs the transaction again |
| Constraint violation | A unique key it wrote is held by another row on the head | Reports it |
| `BaseTooOld` | The transaction was open over an hour | Runs it again |
| `InDoubt` | No answer in 60 seconds | `resume`, as today |

- **How the two rejections are told apart.** Both are `CommitRejection::Conflict`
  with a detail. Its first byte is the kind: 1 for a serialization failure, followed
  by `[table u32][row u64]` (row 0 for the table itself, table 0 for the catalog); 2
  for a constraint violation, followed by `[table u32][index u16][row u64]`. An empty
  detail means the commit was not made through the handle, or its log does not read.
  `tables::Rejection::of(&err)` decodes it.
- **`model::worth_another_attempt` is wrong for this model**: it takes every
  `Conflict` as worth another try. `tables::worth_another_attempt` answers yes for a
  serialization failure and `BaseTooOld`, and no for a constraint violation.
- **The third way.** A transaction that touches so many rows of tables the head also
  changed that its replay passes `evaluate_timeout` (30 seconds) is answered
  `Unavailable`, sent again until `commit_timeout`, and ends `InDoubt`. It is not
  added. This is outside the two failures you named. It cannot happen on the head, or
  for tables the head left alone. What bounds it is the number of row entries times
  the table's indexes, at the cost of a probe (section 8). Step 4's numbers say how
  many rows that is; a limit checked on the client at commit is left for later
  **(agreed)** (section 16).

## 12. What it guarantees, and what it does not

- **Snapshot isolation.** A transaction reads its base and its own writes. Of two
  that write the same row, the second is rejected.
- **Unique and primary keys hold**, across everything committed.
- **Reads are not checked** **(decided)**. Two transactions can each read what the
  other writes and both be added (write skew). A row that another commit inserts
  after the base is not seen and not checked (a phantom). A transaction that must
  guard a row writes it.
- **Absence is guarded only by a unique index.**
- **No rule between tables**: no foreign keys.
- **No rule across partitions**, as for every type.

## 13. Tests

In `src/model/tables/tests.rs` and `tests/`, on a `SimCluster` with small caps, as the
collections' tests are.

- **The store**: rows of every type, NULLs, the escape (bodies full of `0xFE` and
  `0xFF`), the row cap and which values go large, against a model in memory.
- **The catalog and schemas**: create, drop, names, what each refuses, a schema read
  back as written.
- **Indexes**: order under each type and both collations, NULLs, ties, uniqueness,
  every read, against a sorted model; the composed order after random inserts,
  updates and deletes. Each type with both forms of slot (an index on a number that
  refuses its prefix included), and the same answers from each; a prefix never orders two values against the index's
  order; an index of a NULL and the lowest INTEGER, whose prefixes are equal.
- **The version rule**: after random transactions, a row whose content differs
  between two entries has a different version, a large value changed alone included.
  This is the test of section 7's rule.
- **Coverage**: after every commit of the random tests, every key the transaction
  edited is in the set the log covers; and a handle made to skip an entry on purpose
  is refused `Uncovered`.
- **Every row of section 10's table**, run on a partition.
- **The merge against a serial run**: for a merged commit, the merged entry's tables
  and indexes are what the same calls give when made alone on the head.
- **The whole-table path and the four passes give the same tree** for a table the
  head left alone, with the path forced off.
- **Swaps**: two unique values swapped, and a delete with an insert of its key, merge
  beside another client's change to the table.
- **Leases**: two clients leasing at once get runs that do not overlap; a dropped
  transaction's ids are not used again; a transaction that leases part way commits;
  a table created and filled in one transaction commits on the head and off it, and
  the next client's lease starts after the ids it used.
- **A model test with faults**, in `partition_tests`' style: random clients against a
  model, with crashes and changes of primary, checking that every committed entry is
  a serial run of its commits and that every index is in order.
- **A deliberate break for each rule**, as the earlier plans ran: the version check
  dropped, pass 2 and pass 4 swapped, a `Large` key not taken, the whole-table path
  taken when the head changed the table. Each must fail a test.

## 14. Files

| File | Holds |
| --- | --- |
| `src/model/tables.rs` | The type string, the keys, `Db`, `Model`, the registration |
| `src/model/tables/value.rs` | `Type`, `Value`, the row codec and the escape |
| `src/model/tables/schema.rs` | `TableDef`, the schema's encoding, `Collations` |
| `src/model/tables/store.rs` | The layout's interface, and the `Rows` layout |
| `src/model/tables/index.rs` | The slot's form, the comparator, keeping an index in order, uniqueness |
| `src/model/tables/catalog.rs` | Names, table ids, create and drop |
| `src/model/tables/lease.rs` | The id cache and the lease commit |
| `src/model/tables/handle.rs` | `Tx`, `View`, the log's entries, commit and coverage |
| `src/model/tables/merge.rs` | The merge function, `Rejection`, `worth_another_attempt` |
| `src/model.rs` | `registry()` registers `tables` too |
| `src/bin/load/` | A `tables` scenario, for steps 4 and 7 |

Nothing under `src/magoi`, `src/partition`, `src/btree` or `src/collections` changes.
If a step finds it needs a change there, it stops and asks.

## 15. Build order

One step at a time, each ending with the three checks and a report, as
`docs/handoff.md` section 1 says.

1. **The store.** `Value`, the row codec, the `Rows` layout and large values, over
   `Snapshot` and `Edit`. No partition type yet.
2. **The catalog and the handle.** Schemas, `create_table`, `drop_table`, `Db`, `Tx`,
   `View`, the row calls without indexes, versions, the log and the commit stamp,
   coverage. The type is registered with a merge function that checks the stamp,
   accepts on the head, and answers a serialization failure off it. Leases work, and
   run again when they lose. Until step 5, a transaction that leases part way has
   moved the head under itself (section 6), so its own commit is a serialization
   failure and is run again, with the cache now filled. The tests of steps 2 to 4
   commit in a loop, or call `reserve_ids` first.
3. **Indexes and constraints**, on the client: the comparator, order, uniqueness,
   NOT NULL, the reads. Both forms of slot (section 8): row ids alone, and row ids
   each with a prefix, chosen by the first column's type and the index's definition,
   and stored in the schema. A test that a prefix never orders two values against the
   index's order, for random values of every type and both collations.
4. **Measure. A gate.** A `tables` scenario in the load tool, run on the second
   machine: a row by id, an insert with no, one and three indexes, and an index read,
   at ten thousand, a hundred thousand and a million rows. The scenario reserves its
   ids before it starts timing, so that no measured commit is rejected and run again
   for its own lease. The indexes measured: on an INTEGER column, with its prefix
   and, declared `without_prefix`, without one, to show what the prefix saves; on a TEXT column of distinct leads, with and without a prefix; and on a
   TEXT column whose values share their first 8 bytes, with and without, where a
   prefix should gain nothing. Each runs with and without the cache of probed rows.
   Entries that carry their values are a different record, and are built and measured
   only if you ask for them after seeing these numbers. You decide from the numbers,
   before the merge is built, whether anything changes: the cache kept or not, and
   whether the cost of an index on text calls for the third form.
5. **The merge, without rows.** The replay of `Lease`, `Create`, `Drop` and `Table`,
   and the whole-table path. A table the head changed is still a serialization
   failure.
6. **Rows in the merge.** The four passes, uniqueness on the head, large values, the
   details, `Rejection` and `worth_another_attempt`.
7. **The tests of the whole**, and numbers: section 10's table, the model test with
   faults, the deliberate breaks, and the load tool's scenario with several writers
   on one table.
8. **Tidy-up.** `CLAUDE.md` (the index of rules files, the guide's table of what to
   keep current, "Plans not built yet"), a rules file for the model, the client guide
   (a `tables.md`, and `introduction.md` sections 4, 7 and 8), `docs/handoff.md`.

## 16. Later

Not part of this plan:

- **The column layout.** A sorted list of the table's row ids gives each row a
  position; each fixed-width column is a list of slots at those positions, read
  without a search; each TEXT column is a map from row id to string. It needs a
  fixed-width list whose width is known only at run time, which `collections` does
  not have (`FixedWidth::WIDTH` is a constant). An insert is one edit for each
  column.
- **A row a record**, as a third layout: a row is found in one walk and merged by the
  library's record-level rules, at a block a row. Worth measuring beside the other
  two.
- **Changing a schema**: adding and removing columns, adding an index to a table that
  has rows, renaming.
- **Foreign keys, CHECK constraints and defaults.** A foreign key would be a logged
  assertion that the merge checks on the head.
- **Indexes in descending order, or on part of a value.**
- **Checked reads**, to close write skew and phantoms. The merge would have to know
  what other commits wrote, from their logs or from memory, as we discussed.
- **Merging changes to different columns of one row.**
- **A limit on a transaction's row entries**, checked at commit, so that one too large
  to replay fails early (section 11).
- **Streaming a large value in**, and a removal of a key range in the tree, which
  `drop_table` would use.
- **The merge function keeping parsed schemas** between commits.
- **Reclaiming** the records of dropped tables' old versions, with the pruning of old
  snapshots.

## 17. What I checked in the code

Read for this plan, on 21 November 2026:

- `Proposal` gives the base and the head each as an index and a root, and
  `base_is_head` compares roots, so a base just under a no-op entry counts as the
  head (`src/partition/merge.rs`).
- A verdict's entry is appended at the log's length plus one, and the head given to
  the function is the commit point (`src/partition.rs`, `src/partition/replicate.rs`).
  This plan no longer depends on either.
- `named`'s commit and merge function, its stamp included (`src/model/named.rs`).
- `Tx::edits()` lists every key edited, in memory, a failed edit included
  (`src/magoi/tx.rs`).
- `Registry::register` takes a closure, so a registration can carry a set of
  collations; `Model::merge_function` takes nothing (`src/partition/merge.rs`,
  `src/model.rs`).
- `FixedWidth::WIDTH` is a constant (`src/collections/codec.rs`).
- `DelimitedList::search_by` gives the comparator the entry's bytes
  (`src/collections/delimited.rs`).
- `TreeCaps::DEFAULT` has 4,096-byte leaves (`src/wire/partition.rs`).
- `DelimitedList`'s default entry limit is 1,024, and `Sequence` is 8 bytes with
  `next` and `current` (`src/collections/delimited.rs`, `src/collections/queue.rs`).
- `Merge::unchanged` compares the base's record with the head's, and `take` makes the
  merged record the proposal's, removing it if the proposal has none
  (`src/model/merge.rs`).
- The trait `Collation` does not require `Send` or `Sync`. `Bytewise` and
  `AsciiCaseInsensitive` are both, but `Collations` must ask for them, since the merge
  function is sent to the worker's thread (`src/collections/strings.rs`).

Taken from the guide and the rules files, not read in the source: the delimited
search's bound on turns, `replay`'s behaviour, and that a leaf holds one record's
bytes.

## Assumptions to confirm

**Your answers.** On 21 November 2026 you answered all thirteen, asked as questions:

- **Accepted as written:** 1 to 3, 5 to 8 and 10 to 13. Where one offered a choice,
  that is the choice I proposed: the version in the row (1), one record a table (2),
  the row not in the log (7), and no limit on the client yet (12).
- **Changed (4):** an index on an INTEGER, REAL or BOOLEAN column has the prefix
  unless its definition refuses it. The plan gave no way to refuse; you chose "Allow
  opting out". BLOB treated as TEXT you accepted. The third form of index stays open
  until step 4's numbers, as the plan has it.
- **Accepted after weighing the other choice (9):** you first chose that creates of
  different names merge. Asked how table ids would then stay unique, you wrote: "What
  about a conflict on clashed table_id in the merge function? Schema mutations likely
  will never happen concurrently - only one admin client will make changes to the DB,
  so a Conflict being raised on concurrency schema changes would actually be
  desirable." Two creates at once always take the same id, so that is the plan's rule
  for creates. Asked about the rest (a create beside a drop, two drops of different
  tables), you chose that every change to the catalog conflicts. So 9 stands as
  written, and table ids are not leased. In the same round as your proposal you had
  chosen "Same name fails, others merge": a create of a name the head already has is
  a serialization failure, not a violation, and drops and creates of different names
  merge with each other. The first half stands, and the rule gives it. The second
  half your last answer replaced: they conflict too.

Each is marked **(agreed)** or **(decided)** where the plan states it. The list below
is as it was asked, with 4 brought up to date.

1. **The stamp is a version the row carries, and the transaction logs the version it
   saw** (section 7), in place of the commit index you approved. *The other choice:*
   the commit index, with every row of a merged commit written again, no whole-table
   path, and the merge accepting only when the base's index is the head's.
2. **Rows are packed in one record a table, in row id order**, as a `DelimitedList`
   with an escaped body (section 4). *The other choices:* a row a record, or columns
   (section 16).
3. **Only the row layout is built**, with the layout a property of the table so that
   columns can follow.
4. **Indexes are lists of row ids**, as I read "a unique row_id which indexes use to
   define order" (section 8). On 21 November 2026 you decided the slots: a prefix of
   the value for INTEGER, REAL and BOOLEAN, and for strings only where the index asks
   **(decided)**. Two readings of that were mine: an INTEGER, REAL or BOOLEAN index
   always has the prefix, with no way to refuse it, which you changed (its definition
   may refuse); and BLOB is treated as TEXT, which you accepted.
   *Still open:* the third form, entries that carry their values, built only if you
   ask after step 4's numbers.
5. **The types** are INTEGER (`i64`), REAL (`f64`), TEXT, BLOB and BOOLEAN, each
   nullable or not.
6. **The limits:** a row entry of at most 1,024 bytes; a TEXT or BLOB value over 255
   bytes always large; a lease of 256 ids.
7. **A row entry of the log does not hold the row**: the merge reads it from the
   proposal. *The other choice:* the row in the log, which writes every row twice and
   saves the merge its reads of the proposal.
8. **Several NULLs are allowed in a unique index.** A primary key's columns are not
   nullable.
9. **Creating or dropping a table merges only if no other commit changed the catalog
   since the base**, and a drop only if nobody changed the table. Otherwise it is a
   serialization failure, and running it again works.
10. **Indexes are declared when a table is created.** Adding one later, and every
    other change of schema, is left out.
11. **A constraint is checked at each call on the client and on the final state in
    the merge**, so a change that breaks a unique key part way through a transaction
    is refused at the call.
12. **A transaction too large to replay ends in doubt**, with no limit on the client
    in this plan (section 11).
13. **The names:** the type `"tables"`, the module `db::model::tables`, and the calls
    of section 9.

## Implementation notes

### Step 1: the store (built 21 November 2026)

Built: `src/model/tables.rs` (the keys, the system keys, `MAX_ROW`, `INLINE_MAX` and
the model's `Error`), `tables/value.rs` (`Type`, `Value`, the row codec and the
escape) and `tables/store.rs` (the layout's interface, `Shape`, and the `Rows`
layout with large values), with tests in `tables/tests/` (`codec`, `keys`, `store`).
Nothing outside `src/model/` changed but one line of `src/model.rs`
(`pub mod tables;`). The type is not registered yet; that is step 2.

Where the code fills in what the plan leaves open, or reads it freely:

- **The interface is a row's stored form, not its bytes.** `Shape` (a table id, a
  `Layout` and the columns' ids and types) has `get`, `put`, `remove` and `scan` over
  `Stored` (a version and a `Cell` for each column, a `Cell` being a value or the mark
  of a large one), and `values`, `load_all`, `load` and `large`, which read large
  values. `write` and `erase` put and take out a row alone, without touching large
  values' records, for the merge, which copies a row from the proposal and takes the
  records itself. A second layout would implement the same calls, so nothing above
  the store sees an entry.
- **Encodings the plan did not fix:** the version is big-endian; the null bits start
  at the lowest bit of the first byte; REAL is its bits big-endian; a TEXT or BLOB
  length plus one is stored as an INTEGER's magnitude is, so the large mark is the
  byte `0x80`.
- **INTEGER's seven bits to a byte mark the last byte, not the others** (your choice,
  21 November 2026). The groups go low bits first, and the top bit is set on the last
  byte alone. With the top bit on every byte but the last, as first built, a large
  magnitude came out as bytes that are mostly `0xFF`, which the escape doubled:
  `i64::MIN` was 10 bytes and 19 escaped. Now every byte but the last is below
  `0x80`, and only a last byte whose seven bits are `0x7E` or `0x7F` is escaped, one
  byte more; a number of 10 bytes never is, since its last byte holds bit 63 alone.
  So an INTEGER takes at most 10 bytes in the row, `i64::MIN` and `i64::MAX`
  included, and the plan's "1 to 10 bytes" holds after the escape too.
- **"Longest" is by escaped length**, the first column on a tie, since that is what a
  value costs the row: a BLOB of 200 bytes of `0xFF` goes large before TEXT of 250.
- **A large value kept as it was stays large.** An update passes `Cell::Large` for a
  large value it does not change, and its record is not written again, even if the
  value would now fit inline. Placing values again from scratch would read and
  rewrite the record on every update of the row.
- **Two values are equal by REAL bits**, so a NaN equals itself and `0.0` differs
  from `-0.0`, matching `total_cmp`'s order for indexes.
- **The errors, names mine:** `Error::RowTooLong`, `WrongValue` (a value of another
  type than its column's), `ColumnCount`, `Malformed` (a record that does not read
  as the model's) and `Stored` (a collection's own error), each inside
  `magoi::Error::Model`, found by `Error::of`. `put` checks everything before it
  edits, so a refusal changes nothing.
- **The tests use a `named` partition**, as the step has no type of its own; the
  table keys lie below its system keys.
- **To remove in step 2:** the store's `#![cfg_attr(not(test), allow(dead_code))]`
  and the same attribute on the key helpers in `tables.rs`, needed while only tests
  call them. (Removed in step 2, but for `index_key` and, added in step 2,
  `Collations::get`, which step 3 uses.)

### Step 2: the catalog and the handle (built 21 November 2026)

Built: `tables/schema.rs` (`Column`, `TableDef`, the schema and its encoding,
`Collations`), `tables/catalog.rs` (names, table ids, reading a table),
`tables/lease.rs` (the id cache and the lease commit), `tables/handle.rs` (`Db`,
`Tx`, `View`, `Rows`, the log's entries, the commit and coverage) and
`tables/merge.rs` (`Tables`, the model and its merge function as this step has it);
in `tables.rs`, `KIND` (`"tables"`), `Table`, `register_with` and the errors.
`model::registry()` registers the type with the library's two collations. Tests in
`tables/tests/`: `schema`, `catalog`, `rows`, `leases`, `merge`, beside step 1's.
Outside `src/model/`, nothing changed. Beside the code, lines that had become wrong:
the registry's description in `src/model.rs`, `.claude/rules/model.md` and the client
guide (`introduction.md` section 4 and `merge-functions.md` sections 2 and 4 now say
the registry has `tables` too, still being built); the plan's Status line,
`CLAUDE.md`'s "Plans not built yet" and `docs/handoff.md` section 12 say steps 1 and 2
are built.

Departures, and choices the plan left open:

- **No indexes in `TableDef` yet.** Section 9's snippet has `indexes`; this step has
  only `name` and `columns`, and step 3 adds the field with the code that keeps
  indexes. Storing a definition the handle does not maintain would leave indexes out
  of order.
- **A row inserted and deleted in one transaction keeps its `Row` entry** (seen none),
  and its `Large` entries, where section 9 says it leaves none. Its edits are still in
  `Tx::edits()` (the edit log keeps a key whose edits cancel out), so without the
  entry the rows record and the large keys are uncovered, and the commit would be
  refused as `Uncovered`. In the merge the entry does nothing: the head has no such
  row, and the proposal has none either. In the same way a table created and dropped
  in one transaction keeps its `Create` and its `Drop`, since `TABLE_IDS` was edited.
- **The first write to a table in a transaction checks its schema in the
  transaction's tree** (`NoTable` if it is missing, `TableChanged` if it differs),
  and a lease checks it on the head it commits on. Without it, a table handle read
  before another client dropped the table would write rows of a table that does not
  exist, accepted on the head with no check. Reads do not check: a table that is gone
  has no rows. The schema is compared, not only found, because a table id is given
  again when the transaction that took it never committed (section 1 says a table id
  is never used again; that holds once the table is committed): a handle on such a
  table then names another one, and is refused `TableChanged`.
- **A lease whose last attempt ends in doubt is `Error::LeaseInDoubt`**, not the
  lease's own `InDoubt`, which an `insert` would otherwise return: a caller following
  the guide would resume that pending commit, get a head, and take its own
  transaction, never sent, as committed.
- **The lease commit is the model's one loop.** It runs `Backoff::default()`'s
  attempts: a rejection worth another attempt waits and leases again, and a lease in
  doubt is left (not resumed) and made again, since a wasted run is all it can cost.
  It reads its run from a view of the head its commit returned, so step 5 changes
  nothing on the client. The cache's lock is never held across the commit.
- **Until step 5, a transaction that inserts more ids than a lease gives can never
  commit without `reserve_ids`.** A run that leases is refused, and the ids it took
  are gone; a run again starts with what the last lease left, so it ends only if a
  lease is longer than the transaction's inserts (256 by default). A bulk load of more
  rows than that into a table that exists calls `reserve_ids` first. The step-2 tests
  do so, or keep their inserts below the lease's length.
- **Schemas:** column ids and index ids are given out from 1; a TEXT column without
  `collate` stores `"binary"` (`DEFAULT_COLLATION`); a column's name and a
  collation's are 1 to 255 bytes, like a table's (`MAX_NAME`); a table has at least
  one column, and at most 8,080, so that a row of NULLs fits. The encoding is in
  `schema.rs`'s documentation, with the catalog's in `catalog.rs` (the id seven bits
  to a byte, 5 bytes) and the log's in `handle.rs` (big-endian numbers, `seen` 0 for
  an inserted row, since versions start at 1).
- **The rejection's detail** is big-endian, as `merge.rs` documents. Until the replay
  is built, the serialization failure off the head names table 0 and row 0.
- **The calls, names mine where the plan gives none:** `Tx::delete` returns whether
  the row was there (a missing row is not an error); `update` of a missing row is
  `NoRow`, of a missing column `NoColumn`; `Table` has `id`, `name`, `columns` and
  `column_id`; `tables()` returns the names as a `Vec`; `Tx` and `View` are a
  `Snapshot` (reads only, as `named`'s handles are), never an `Edit`; `LEASE_IDS` is
  public (256); a lease's length is otherwise fixed, but for a test-only setter. The
  errors added: `NotNull`, `WrongType`, `TableExists`, `NoTable`, `TableChanged`,
  `BadDefinition`, `DuplicateColumn`, `NoCollation`, `NoColumn`, `NoRow`,
  `LastVersion` (a row at `u32::MAX`, refused rather than wrapped), `LeaseInDoubt`,
  `Interrupted` and `Uncovered`.
- **An insert refused for its length still takes an id**, from the cache or from a
  new table's sequence. Ids are not dense, so nothing depends on it.
- **Not tested in this step:** a lease that ends in doubt, and a table created and
  filled off the head (section 13 asks for both on the head and off it; off it is
  refused until step 5). The deliberate break of the version rule (updates that do
  not raise it) was run by hand and failed both version tests.

### Step 3: indexes and constraints (built 21 November 2026)

Built: `tables/index.rs` (the two forms of slot, the prefixes, the comparator, taking
a row out and putting it in, the holder of a unique key, and the reads); in
`schema.rs`, `Index` and its place in the schema's encoding, the decision of each
index's form, and prefix functions in `Collations`; in `handle.rs`, the indexes kept
by `insert`, `update` and `delete`, uniqueness checked at each call, and
`index_from`, `index_range`, `index_len` and `index_at` on `Tx` and `View`;
`TableDef::indexes` and `Table::indexes`; errors `Duplicate` and `NoIndex`. Tests in
`tables/tests/indexes.rs`. Both dead-code allowances of steps 1 and 2 are gone.

Departures, and choices the plan left open:

- **A BOOLEAN's prefix is 1 for false and 2 for true** (in the last byte), not 0 and
  1, so that it is never all zeros, a NULL's prefix: an index of a BOOLEAN column
  then never reads a row, NULLs apart. INTEGER's lowest value and REAL's lowest bit
  pattern still share the zeros with NULL, and read rows when both sides have them,
  as section 8 says.
- **`with_prefix` on TEXT whose collation has no prefix function is refused**
  (`BadDefinition`), where section 8 says such an index reads a row at every
  comparison. Asking for a prefix that cannot be made would store 8 bytes a slot for
  nothing, and the schema would not say whether the slots hold real prefixes or
  zeros, so a client with the function and one without could write the index
  differently. You decided on 21 November 2026 to keep the refusal **(decided)**. Without `with_prefix`, any collation is fine. `Collations::with` adds a
  collation without a prefix function and `Collations::with_prefix` with one; the
  library's two have one each, `"binary"` the first 8 bytes and `"nocase"` the first 8
  in ASCII lower case, padded with zeros.
- **A slot of the row searched for compares equal without a read**, since a row has
  one place. So taking a row out of an index does not read that row, and the order of
  edits section 8 asks for (out before the row changes, in after) is kept by the
  handle but is no longer needed for the row itself; other rows the search reads are
  unchanged by the call.
- **Index columns are named in the definition and stored by id.** A key may give
  fewer values than the index has columns: it then compares the first ones.
  `index_range` takes two `Bound<&[Value]>`, `Included` and `Excluded` meaning the
  first row holding the key and the row after the last, for each end;
  `index_from(key)` is from `Included(key)` on. Each returns an `IndexRows` iterator.
  A key with more values than the index has columns is `ColumnCount`, and one of
  another type `WrongValue`.
- **`Index::new(..).unique()`** makes a unique index that is not primary, a call the
  plan does not name. `Index::primary` is unique, and refused on a nullable column
  (`BadDefinition`), as is a second primary key, an index naming a column twice or
  none, two indexes of one name, and a column the table does not have (`NoColumn`).
- **Uniqueness is checked against the transaction's tree before the call edits
  anything**, and an update checks only the indexes whose values for the row change
  (by `Value`'s equality, so a change to a key the collation calls equal, "Ann" to
  "ANN", moves the row and checks it, and finds only the row itself). The holder of
  a key is found by a search for the key alone, then a look at the slot found and the
  one after, since the row itself may be one of them.
- **A delete now reads the row before it edits**, to take it out of each index. So
  the step-2 test `a_call_that_fails_part_way_leaves_a_transaction_that_cannot_commit`
  no longer fails part way with a bad rows record (the read fails first, with nothing
  edited); it now breaks an index record instead, so that an insert writes its row
  and then fails putting it in the index. Its expectation, `Interrupted`, is the same.
- **A handle without a collation an index uses** cannot read or edit that index
  (`NoCollation`), since the order would be wrong.
- **Coverage of indexes:** a commit's `Table` entry for a table covers every index
  key of the table, and each `Row` entry the rows record, so a row left out of the
  log is still uncovered.
- **An empty key** (`index_from(t, i, &[])`) is equal to every row and reads none.
- **Tests:** the prefix rule for random values of every type and both collations;
  a model test of fifteen indexes (every type with and without a prefix, two
  collations, two of two columns, one unique) through random inserts, updates and
  deletes, every read checked against a sorted model; NULLs and `i64::MIN`; unique
  keys of one and two columns, and swaps made in an order that keeps the key; what a
  definition refuses, and a schema with indexes read back; the stored bytes of both
  forms of slot; and a prefix that decides reading no row, shown by breaking the rows
  record under it.
- **Not built in this step: the cache of probed rows** (section 8, end). Step 4
  measures with and without it, so it is built there, before the measurement.
- **Deliberate breaks, run by hand:** equal all-zero prefixes taken as deciding
  failed the NULL test and the model test; a REAL prefix that ignores the sign failed
  the prefix test and the model test. Both restored.

### Step 4: the measurements (run 21 November 2026)

Built:

- **The cache of probed rows** (section 8, end), in `index.rs` (`Probes`): for one
  transaction or one view, the values of the rows its index searches read, by
  table, row and column position, up to 4,096 rows, emptied when full. A
  transaction forgets a row when it writes it, before and after the call's edits,
  and a table when it drops it. Each `Ix` takes it as an optional argument, so the
  merge can use it in step 6. **Off by default**: `Db::with_probe_cache(true)` turns
  it on (the name is mine). The index model test runs with it off and on, and the
  run with it on checks that the cache answered probes.
- **`Tx::load_table(def, rows)`**, a public call the plan does not list: it creates
  a table and fills it in one call, writing the rows record, the indexes (sorted in
  memory with the same comparator and prefixes) and the large values whole, and
  logging what creating the table and inserting each row would log, so coverage
  holds and the merge of step 5 needs nothing new. A test checks that it builds the
  same bytes as plain inserts, for 120 rows of every index form with large values,
  and one that a duplicate unique key is refused before any edit. Inserts one by one
  could not have loaded a million rows into the indexes that read rows.
- **The `tables` scenario** of the load tool (`src/bin/load/tables.rs`, not in
  `all`; `--rows` and `--ops`). At each size it loads eight tables of the same rows
  (id; `k`, a random INTEGER; `t`, 12 random letters; `s`, `U0000000` and 10
  digits, the same first 8 bytes in every row): `plain` with no index, `k` and
  `k_np` (INTEGER with and without its prefix), `t_p` and `t` (TEXT of distinct leads
  with and without), `s_p` and `s` (TEXT of a shared lead with and without), and
  `three` (`k`, `t` and `s`, each in its default form). It times a row by id and an
  index read through one view, an insert alone (many in one transaction) and an
  insert as a whole transaction (begin, insert, commit), each table without and then
  with the cache, one after the other. Ids are reserved before each timed run.

Run on the second machine, syncing on, 4 KiB leaves, a 16 MiB block client cache, a
1 GiB tree memory budget; 400 calls a run (100 whole transactions) or 5 seconds,
whichever came first. The disk probe was 2.7 MB/s before and 2.5 MB/s after. A
first run, which timed every table without the cache and then every table with it,
was put aside: the block client's cache had changed between the two passes (an index
that never reads a row went from 23 to 111 µs "with the cache"). The full output is
`~/db_work/results/tables-all.txt` there. Medians:

| Call | 10k | 100k | 1M |
| --- | --- | --- | --- |
| A row by id | 18 µs | 29 µs | 1.70 ms |
| An insert, no index | 14 µs | 24 µs | 80 µs |
| An insert as a whole transaction, no index | 6.2 ms | 9.8 ms | 12.6 ms |
| Loading one table (with its commit) | 37 to 92 ms | 0.39 to 0.61 s | 3.6 to 7.8 s |

Index reads, the first row id from a random row's key, without / with the cache:

| Index | 10k | 100k | 1M |
| --- | --- | --- | --- |
| `k`, INTEGER, prefix | 9 / 12 µs | 89 / 21 µs | 0.81 / 0.19 ms |
| `k_np`, INTEGER, no prefix | 275 / 179 µs | 493 / 271 µs | 64 / 21 ms |
| `t_p`, TEXT of distinct leads, prefix | 109 / 114 µs | 206 / 219 µs | 5.3 / 5.4 ms |
| `t`, the same, no prefix | 287 / 158 µs | 488 / 278 µs | 18 / 37 ms |
| `s_p`, TEXT of a shared lead, prefix | 331 / 184 µs | 542 / 251 µs | 7.1 / 9.2 ms |
| `s`, the same, no prefix | 381 / 171 µs | 566 / 279 µs | 17 / 6.6 ms |

Inserts, the call alone, without / with the cache:

| Table | 10k | 100k | 1M |
| --- | --- | --- | --- |
| `k` | 19 / 20 µs | 111 / 66 µs | 209 / 318 µs |
| `k_np` | 231 / 166 µs | 425 / 322 µs | 56 / 41 ms |
| `t_p` | 68 / 73 µs | 81 / 96 µs | 0.78 / 0.94 ms |
| `t` | 216 / 173 µs | 420 / 331 µs | 50 / 44 ms |
| `s_p` (see below) | 204 / 150 µs | 367 / 208 µs | 578 / 471 µs |
| `s` (see below) | 191 / 147 µs | 374 / 211 µs | 645 / 459 µs |
| `three` | 452 / 269 µs | 778 / 585 µs | 60 / 28 ms |

An insert as a whole transaction is 6 to 18 ms in every case where the call is under
a millisecond (the commit, on that disk); at a million rows it is 62 to 65 ms for
`k_np` and `t`, and 77 / 85 ms for `three`.

What I read in them, for your decision:

- **The prefix decides at a million rows.** For INTEGER it makes a read 80 times
  faster (0.81 ms against 64 ms) and an insert about 270 times; for TEXT of
  distinct leads about 3 times on a read and 65 times on an insert. Without a
  prefix, every comparison reads a row, and at a million rows (a rows record of about
  55 MB and indexes of 8 or 16 MB a table, against a 16 MiB block client cache) those
  reads go to the block servers: 20 to 65 ms a call on that machine.
- **A TEXT read with a prefix still reads rows**: the slot found has an equal prefix,
  so its row decides, and the search reads one or two rows (5 ms at a million rows,
  against 0.8 ms for INTEGER).
- **A prefix of a shared lead gives nothing**, as section 8 says: `s_p` and `s` are
  within the noise of each other.
- **The `s` and `s_p` inserts land at the end of the index** (new values are larger
  than every loaded one), so their searches read the same rows each time, which stay
  in the block client's cache: they are not what a random insert into such an index
  costs, which is about `t`'s.
- **The cache of probed rows helps where rows are read, and where many calls share a
  view or a transaction**: 1.5 to 2 times at 10k and 100k on the indexes without a
  prefix; at a million rows 3 times on `k_np` reads and 2 on `three` inserts, but
  worse on `t` reads (18 against 37 ms), so at that size the block cache's state
  moves the numbers more than the cache does. It cannot help one insert a
  transaction, where the commit dominates. It changes nothing for an index whose
  prefix decides.
- **A row by id at a million rows is 1.7 ms**: the rows record's search of up to 27
  turns misses the block client's cache too.
- **Not measured**: entries that carry their values (the third form), and a larger
  block client cache, which would change every number at a million rows.

**Your decision** (21 November 2026), from these numbers: the cache of probed rows
stays **(decided)**, and the third form of index, entries that carry their values, is
not built **(decided)**. The cache stays off by default, as built, until you say
otherwise.

### Step 5: the merge, without rows (built 21 November 2026)

Built in `tables/merge.rs`: off the head, the log is replayed on the merged tree and
kept as it is (`Lease` adds `n` to the merged tree's sequence, its table's schema
there; `Create` and `Drop` take the catalog and the table ids if the head left both
as in the base, `Create` taking the new table's schema and sequence and `Drop`, once
the head left the table's schema and rows record alone, removing every key of the
table from the merged tree; `Table` asserts the schema is as in the base), then each
table with row entries goes by the whole-table path if the head left its rows record
as in the base (its rows record, every index of its schema on the merged tree and
every `Large` key taken from the proposal, no row read), and is a serialization
failure of the table, row 0, otherwise, until step 6. The module's documentation
gives the steps.

Departures, and choices the plan left open:

- **A log that does not read as the handle writes it** is a violation with no
  detail, as section 11 says of a log that does not read: a `Row` or `Large` entry
  that does not follow its table's `Table` entry, a second `Table` entry for one
  table, or a lease past `u64::MAX`.
- **A catalog conflict names table 0**, as section 11 says; a dropped table whose
  schema or rows another commit changed, a lease for a table the merged tree lacks, a
  `Table` assertion that fails and a table the head also wrote each name the table,
  row 0.
- **The schema the whole-table path takes the indexes of** is read from the merged
  tree: the head's, which the `Table` assertion found as the transaction saw it, or the
  one a `Create` of the same commit took.

Step 2's tests whose expectations changed, since a commit off the head now merges
where the step-2 merge refused it: `two_leases_at_once_…` (now
`two_leases_at_once_both_go_through_and_the_second_follows_the_first`: the second
lease gets the run after the first's, where it was refused);
`a_transaction_that_leases_part_way_…` (now
`…_commits_by_the_whole_table_path`: merged after its own lease, where it was
refused and run again); `a_commit_off_the_head_is_a_serialization_failure` (the
detail now names the table); `random_transactions_keep_the_version_rule` (it asserted
that transactions leasing part way were run again; it now asserts that none was, and
that more than three were merged off the head of their own lease). Nothing in them
was loosened: each now asserts the step-5 answer.

New tests in `tables/tests/replay.rs`, from section 10's table where this step
decides the answer: inserts into two tables at once (merged by the whole-table path,
indexes and a large value included, and the merged entry keeping B's log and stamp);
writes to one table at once (a serialization failure of the table, until step 6); two
creates at once (a catalog conflict, and run again it goes through with another id); a
create beside inserts, either way round, the created table filled from its own
sequence and the next lease starting after it; a drop beside a write to its table,
either way round; two drops at once; a drop beside another table's write (merged,
every key of the dropped table gone); a lease for a table dropped meanwhile; leases
beside a transaction on their table, either way round; a log that does not read;
the whole-table path taking what the proposal removed (an index slot moved, a large
value made short, rows deleted, and then every row, the rows record and the index
gone); a drop and a create of one name off the head; and a transaction that leases
four times part way and commits the first time.

**Step 2's limit is lifted**: a transaction that inserts more rows than a lease gives
into a table that exists now commits without `reserve_ids`, merged after its own
leases.

Deliberate breaks, run by hand: the whole-table path taken although the head changed
the table failed two tests, and the catalog check dropped failed two. Both restored.

### Step 6: rows in the merge (built 21 November 2026)

Built in `tables/merge.rs`: a table the head also wrote goes by the four passes of
section 10 (the check of each row's version, taking rows out of the indexes they
leave or move in, writing the proposal's rows and taking each `Large` key, and
putting rows into the indexes, a unique one refusing a key another row holds);
`Rejection` (`Serialization { table, row }`, `Constraint { table, index, row }`,
with `decode` and `of`); and `tables::worth_another_attempt`. The serialization
failure of a row names the row; a constraint violation's detail is
`[2][table u32][index u16][row u64]`, the row this commit wrote. The module's
documentation gives the passes.

Departures, and choices the plan left open:

- **Pass 1 reads everything the edits need before any edit**: each row on the
  merged tree and in the proposal, and their values in each index (large values
  read from the merged tree and the proposal). So the passes' edits never wait on a
  read of the proposal, which `Merge` lends only while nothing is edited.
- **A row is taken out of and put into only the indexes whose values for it
  change** (by `Value`'s equality), or which it leaves or joins, as section 10 allows.
  An index whose values did not change keeps the row's slot where it is.
- **The merge does not use the cache of probed rows.** It could, forgetting each row
  pass 3 writes; nothing measured asks for it yet.
- **`worth_another_attempt`** answers yes for a serialization failure, `BaseTooOld`
  and `Stale`, and no for a constraint violation, a conflict whose detail does not
  read, and every other rejection. The tests' commit loop uses it.
- **For the test that the two paths agree**, `Tables` has a test-only constructor
  with the whole-table path turned off; a test cluster registers it in place of the
  crate's.

Tests whose expectations changed, since two writers of one table now merge where
step 5 refused them: `a_commit_off_the_head_is_a_serialization_failure` in
`tests/merge.rs` (now `two_writers_of_one_row_are_a_serialization_failure_of_the_row`:
two updates of different rows now merge, so it has both update row 1, refused with
row 1 named) and `writes_to_one_table_conflict_until_rows_are_replayed` in
`tests/replay.rs` (now `inserts_into_one_table_merge_by_the_four_passes`, asserting
the merge and the index's order).

New tests in `tables/tests/rows_merge.rs`, from section 10's table: changes to
different rows of one table, both indexes and a large value included; a read of a
row another commit updated, not checked; a row two commits wrote, for each of an
update beside an update of another column, an update changed back in a later commit,
a large value replaced, a delete beside an update and an update beside a delete; a
unique key two commits inserted, and an update onto a key another commit inserted
(constraint violations, not worth another attempt); a key deleted after the base,
refused at the call; swaps of unique keys and a delete with an insert of its key,
beside another commit's insert; the four passes and the whole-table path giving the
same records, on two clusters; a server without a collation an index uses (a
violation with no detail when the rows must be replayed, a whole merge when not);
equal values from two commits in an index that is not unique, in row id order; one
commit whose tables go by both paths, and refused whole when one table conflicts; a
row inserted and deleted in one transaction, merged off the head by both paths (its
kept entries do nothing, as step 2's notes say); and `Rejection`'s decoding. The
lease loop now uses `tables::worth_another_attempt` too.

The merge holds every row a commit touched in a table the head also wrote, as the
merged tree and the proposal have it, with its values in each index, before it edits.

### Step 7: the tests of the whole, and numbers (built 21 November 2026)

Built:

- **The merge's cache of probed rows**, as you asked after step 6, to measure:
  `Tables::with_probe_cache(true)` gives each merge a cache of its own, which pass 2
  fills and which forgets every row pass 3 writes. Off by default. `Tables::register`
  registers a configured function (`register_with` uses it). A test moves twenty rows
  of an index that reads rows in one merged commit, with the cache off and on; with
  the forgetting taken out by hand, it failed.
- **The model test with faults** (`tables/tests/faults.rs`): 25 rounds of two to four
  clients a seed, each opening a transaction from one head and making one to three
  random calls on two tables (inserts, updates and deletes; a unique index on a
  nullable INTEGER, an index on TEXT that reads rows and one of two columns; large
  values), committed in a random order. Before a commit a partition server may stop
  or start (the primary, one time in three), and one time in ten two of them stop, so
  that the commit ends in doubt and is resumed once they are back. Each answer is
  checked against a model: an accepted commit must have seen every row it wrote as the
  model has it, and leave no duplicate key; a serialization failure must name a row
  it wrote that the model has moved since; a constraint violation must be a key the
  commit would duplicate. After every commit the head's rows, versions and three
  indexes are checked against the model, which is the serial run of the accepted
  commits in commit order: so this is also section 13's test of the merge against a
  serial run, on contents and index order rather than bytes. One seed runs the merge
  with the cache of probed rows and one without. A run: 112 accepted, 61 merged, 28
  serialization failures, 4 constraint violations, 7 commits in doubt and resumed.
  With the version check dropped by hand it failed at once.
- **`tables-writers`** in the load tool (`src/bin/load/writers.rs`): several writers
  on one table of 100,000 rows, each commit updating a random row's text (which moves
  it in an index that reads rows) or inserting a row, with the merge's cache off and
  then on, each on a system of its own.

Not done here, and why: **faults of block servers** in the model test (with three
block servers each holding every block, a stopped one stops every write; the block
services' own model test covers them); **byte-for-byte comparison with a serial run**
(row versions and ids make the merged records and a serial run's the same only when
the commits touch different rows; the model test compares contents and order).

Section 10's table, row by row, and the test that runs it on a partition:

| Row | Test |
| --- | --- |
| Inserts into `t` both | `replay::inserts_into_one_table_merge_by_the_four_passes` |
| Inserts into `t` and `u` | `replay::inserts_into_different_tables_merge_by_the_whole_table_path` |
| Updates rows 1 and 2 | `rows_merge::changes_to_different_rows_of_one_table_merge` |
| Updates row 1 both; back again; large value; delete | `rows_merge::a_row_two_commits_wrote_is_a_serialization_failure` |
| Unique key `k` both | `rows_merge::a_unique_key_two_commits_inserted_is_a_constraint_violation` |
| Deletes key `k`, inserts `k` | `rows_merge::a_key_deleted_by_a_commit_after_the_base_is_refused_at_the_call` |
| Reads row 1 only | `rows_merge::reads_are_not_checked` |
| Leases both | `leases::two_leases_at_once_both_go_through_and_the_second_follows_the_first` |
| Creates `x` and `y` | `replay::creates_at_once_conflict_and_go_through_when_run_again` |
| Creates beside inserts, either way | `replay::a_create_merges_beside_inserts_in_either_order` |
| Leases part way | `leases::a_transaction_that_leases_part_way_commits_by_the_whole_table_path` |
| Drops beside inserts, either way | `replay::drops_conflict_with_writes_to_their_table_and_with_each_other` |

The deliberate breaks of section 13 were run in steps 5 and 6 (the version check,
passes 2 and 4 swapped, a `Large` key not taken, the whole-table path taken when the
head changed the table) and here (the version check against the faults test, the
merge's cache not forgetting).

**The numbers**, on the second machine, syncing on, 10 seconds each (the disk probe
was 457 kB/s before the run and 2.6 MB/s after; `~/db_work/results/tables-writers.txt`
there):

| Writers | Commits/s | p50 | p99 | Merged | Refused |
| --- | --- | --- | --- | --- | --- |
| 1 | 71.0 | 14.1 ms | 22.5 ms | 0 | 0 |
| 4 | 44.5 | 85.9 ms | 145.7 ms | 447 of 448 | 0 |
| 8 | 45.7 | 173.7 ms | 235.4 ms | 461 of 462 | 0 |
| 1, merge's cache | 68.5 | 14.5 ms | 21.6 ms | 0 | 0 |
| 4, merge's cache | 44.1 | 88.6 ms | 160.9 ms | 444 of 445 | 0 |
| 8, merge's cache | 45.9 | 175.6 ms | 225.4 ms | 464 of 465 | 0 |

What I read in them:

- **With more than one writer almost every commit is merged, and the partition
  commits about 45 a second, against 71 accepted on the head**: the merges run one at
  a time on the partition's worker, so a merged commit costs about 22 ms of the
  worker's time against 14 ms for one accepted, and the latency grows with the
  writers in line. One writer's commits are always on the head.
- **The merge's cache of probed rows changes nothing here**: a commit of one row reads
  each probed row once, so there is nothing to answer twice. It could help a merge of
  many rows into an index that reads rows; nothing measured shows it. It stays off by
  default, on the merge's side as on the client's.
- **No commit was refused**: two writers rarely touch the same row of 100,000.

### Step 8: the tidy-up (21 November 2026)

- `.claude/rules/tables.md`: the model's source, file by file, with its tests and the
  load tool's two scenarios; `.claude/rules/model.md` points to it.
- `docs/client/tables.md`: the client guide's page for the model. Every snippet was
  compiled and run on a `Magoi::local` system as written (the quick start, a range of
  an index, the collations with `register_with`, the commit loop), in a throwaway
  example deleted after; the rows of its two-client table are run by the tests in
  `src/model/tables/tests/`, and its numbers are those of steps 4 and 7.
- `docs/client/introduction.md`: the file table, section 4 (the registry has
  `tables`), section 7 (what a `tables` commit needs) and section 8 (no reads checked
  in `tables`, no query language).
- `CLAUDE.md`: the rules index, the client guide's description and its table of what
  to keep current, the client-work paragraph, and the plan moved from "Plans not built
  yet" to the built plans. `docs/handoff.md` says the plan is built.

Deliberate breaks (section 13), run by hand, each restored: the version check dropped
failed two tests; passes 2 and 4 swapped failed two; a `Large` key not taken failed
two; the whole-table path taken when the head changed the table failed eight.

### After the review (21 November 2026)

You asked for a review by three readers (Fable agents): the storage and indexes; the
handle, leases and merge; the docs, tests and load tool. What they found, and what was
done:

- **A refused `update` could leave a row out of its index** (both the second and the
  third reader). `update` took the row out of each index it moved in before `put`
  placed its values, and `put`'s `RowTooLong` was taken as a refusal that edits
  nothing. A transaction that had written another row of the table committed with the
  row missing from the index, published on the head. Fixed: `update` checks the row's
  placement (`Shape::check_fit`) before it edits anything. A test
  (`an_update_refused_for_its_length_leaves_the_indexes_alone`) fails without the fix.
- **A collation's name was not checked**: an empty one made a table whose schema does
  not read, and one over 255 bytes panicked. Fixed: 1 to 255 bytes, as every name.
- **The column limit ignored the escape**: a table of more than about 4,040 columns
  could hold no row of NULLs. Fixed: the null bits are counted at two bytes each, so the
  most is 4,032 columns (step 2's note said 8,080).
- **A row's length changed with its version**: the version's bytes were in the escaped
  body, so a row at the cap became `RowTooLong` at version 254. Fixed by storing the
  version as the row id is, seven bits to a byte in 5 bytes, which the escape never
  lengthens (step 1's note said big-endian; one byte more a row). A test puts a row of
  exactly 1,024 bytes at versions up to `u32::MAX`.
- **A table handle was trusted by id once a transaction had opened it**: a second
  handle with the same id and another schema is now refused `TableChanged`.
- **Tests that could not fail as they claimed**, now made to: the index models sort
  with an order written apart from `compare_value` (`reference_cmp`), and the prefix
  test checks `compare_value` against it; the test of many rows moved in one merge
  works out the expected names from its calls; the merge function counts, in tests, the
  tables it takes whole and by the passes (`Tables::counting`), and the tests named for
  each path assert it; a `Large` entry left out of the log is refused `Uncovered`; the
  faults test checks a constraint violation's index and that another row holds the
  key. Each was run with the break it should catch: `update` without the fit check,
  the passes dropping updates, the passes switch ignored, BLOB order reversed past 8
  bytes; each failed.
- **The step 4 comparison of the client's cache was not fair**: each table's run
  without the cache came first, so the run with it found a warmer block client cache,
  and an index whose prefix decides, where the cache can do nothing, looked 4 times
  faster with it. The scenario now runs each table once unseen to warm up, then
  without the cache, with it, and without it again (`.2`), and uses the default 64 MiB
  tree memory budget (step 4 ran with 1 GiB). Rerun on the second machine
  (`~/db_work/results/tables-fair.txt`; the disk probe 572 kB/s before, 3.3 MB/s
  after). Medians, without / with / without again:

| Index | 10k read | 10k insert | 100k read | 100k insert | 1M read | 1M insert |
| --- | --- | --- | --- | --- | --- | --- |
| `k` (prefix decides) | 50 / 20 / 20 µs | 19 / 46 / 79 µs | 86 / 22 / 83 µs | 122 / 97 / 120 µs | 0.15 / 0.37 / 0.80 ms | 0.49 / 0.52 / 0.57 ms |
| `k_np` | 287 / 162 / 262 µs | 241 / 148 / 226 µs | 474 / 278 / 464 µs | 410 / 320 / 417 µs | 48 / 38 / 50 ms | 13 / 45 / 12 ms |
| `t_p` | 141 / 47 / 92 µs | 85 / 52 / 60 µs | 216 / 148 / 255 µs | 97 / 96 / 91 µs | 4.3 / 4.4 / 5.6 ms | 0.95 / 0.98 / 0.22 ms |
| `t` | 280 / 111 / 295 µs | 237 / 145 / 236 µs | 459 / 248 / 480 µs | 410 / 315 / 422 µs | 48 / 35 / 50 ms | 50 / 14 / 47 ms |
| `s_p` | 301 / 166 / 298 µs | 229 / 134 / 213 µs | 480 / 275 / 481 µs | 389 / 232 / 380 µs | 4.9 / 8.9 / 19 ms | 0.62 / 0.52 / 0.67 ms |
| `s` | 244 / 184 / 300 µs | 197 / 157 / 210 µs | 466 / 270 / 480 µs | 395 / 220 / 376 µs | 12 / 2.3 / 14 ms | 0.68 / 0.47 / 0.69 ms |
| `three` (inserts) | | 405 / 276 / 425 µs | | 787 / 641 / 797 µs | | 64 / 19 / 20 ms |

  What they say: on the indexes that read rows, the run with the cache was 1.5 to 2
  times faster at 10k and 100k, and the run without it after came back to the first,
  in every one of five indexes and both sizes. But `k`, where the cache does nothing,
  also read 4 times faster in its "with" run at 100k (and at 10k the warm-up did not
  settle it), so run-to-run variation is as large as the effect for the cheapest calls.
  At a million rows the runs vary too much to say anything (`k_np` inserts 13, 45 and
  12 ms). So the cache's gain is likely but not shown. It stays off by default, which
  was your decision, and costs nothing when off.
- **Docs corrected**: the guide's numbers are the rerun's, with the settings they ran
  with; `load_table`'s time is 4 to 8 seconds a table and it holds every row's entry,
  not only the index keys; the call table lists `Db::partition`, `collections`,
  `Tx::base`, `db` and `Rejection::decode`; `introduction.md`'s line on what a `tables`
  commit needs no longer reads as if any other write to a table conflicts.
- **Left as they are** (nits the readers raised): reads through a stale handle find
  nothing rather than `NoTable`, as the guide says; the merge accepts log shapes the
  handle never writes (a `Lease` beside other entries, a `Row` twice), reachable only
  with a hand-built log carrying the right stamp; decoders accept some encodings the
  encoders never write (a varint with a redundant byte, a schema with duplicate ids);
  a forgotten `Row` entry beside another row of its table is not caught by coverage,
  which is by key; `tables-writers` counts refused commits among its calls (it says so
  now; the recorded runs had none).
- **Not tested**, as before: a lease that ends in doubt, and a merge whose block read
  fails.

### After the second review (21 November 2026)

You asked one Fable agent to check the first review's fixes and look for other
correctness issues. It found no bug: each fix held when broken on purpose, except one
that no test reached. What it raised, and what was done:

- **No test reached `TableChanged` for an id the transaction had already opened**
  (`Tx::open`'s first branch; replacing its comparison with `false` passed every
  test). `a_handle_whose_id_went_to_another_table_is_refused` now opens the id through
  the new table and then calls `insert`, `update` and `delete` through the old handle,
  and checks the commit holds only the new row.
- **`steps` exempted errors by kind, not by whether anything was edited.** An `insert`
  into a table created in the same transaction took an id from the table's sequence
  before the row's length was refused, and the transaction went on, one id short. Now
  `Shape::place` (the checks and the placement, no edit; it was `check_fit`) runs
  before every edit in `insert` and `update`, `put_placed` writes the placed row, and
  `steps` takes any failure as one that may have edited (`put`, both at once, is kept
  for the store's tests). One test's expectation changes:
  `a_row_too_long_is_refused_and_the_transaction_still_commits` said the refused
  insert took id 1, so the next got 2; the refusal now edits nothing, so the next gets
  1. It is the test that fails when the placement is moved back after the sequence.
- **The path tests counted loosely or not at all.** The two-paths test asserts exact
  counts (1 whole and 0 by the passes; 0 and 1);
  `inserts_into_one_table_merge_by_the_four_passes` asserts (0, 1); and
  `one_commit_takes_both_paths_and_is_refused_whole` asserts (1, 1) after its first
  commit and a second table by the passes in the refused one. The first review's note
  said "the tests named for each path assert it", which was true of two of them.
- **The column limit guaranteed only a row of NULLs**: a table of 1,100 NOT NULL
  BOOLEAN columns was accepted and took no row. `Schema::define` now also refuses a
  table whose smallest row (NULL where allowed, else the type's shortest value) does
  not fit, so the most NOT NULL BOOLEAN columns is 896; tested at 896 and 897, and a
  row of 896 is inserted both ways. The guide states both limits.
- **Costs**: `Tx::open` compares the schemas only when the handle's `Arc` is not the
  one opened, and `update` no longer encodes the row twice (it places it once).
- **A stale line**: `.claude/rules/load-tool.md` gave the `tables` scenario's tree
  memory budget as 1 GiB; it is the default 64 MiB.

Each fix was broken on purpose and its test failed: the `opened` comparison made
`false`, the smallest-row check dropped, the placement moved back after the sequence,
and the passes switch ignored.
