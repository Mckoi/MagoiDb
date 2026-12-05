# Client guide: tables

`db::model::tables` is the second data model of the library, the type `"tables"`: named
tables of typed rows in one partition, with a schema, indexes and unique keys, whose
commits made at the same time merge row by row. It is the foundation for a relational
database: `db::sql` ([`sql.md`](sql.md)) runs SQL on it, the schema statements, queries
on one table and `INSERT`, `UPDATE` and `DELETE`, each through the calls below; the
model itself has no query language, planner, join or expression. Everything in
[`introduction.md`](introduction.md) about systems,
partitions, views and commits in doubt holds for it; this file says what is its own.

The rustdoc in `src/model/tables.rs` and `src/model/tables/` is the reference for each
call. `docs/table-model-plan.md` is the design, with the measurements.

Every snippet here was compiled and run as written on a local system, on 21 November
2026, section 6's on 22 November, and that of `stoppable` on 4 December. The rows of the two-client tables in
sections 6 and 8 are run by the tests in `src/model/tables/tests/`, on a simulated
cluster. Not run: a lease that ends in doubt, a merge that passes its time limit, and
loading a million rows by inserts (the "hours" in section 7 is worked out from the
measured cost of one insert).

## 1. The model

- **A table** has a name, columns and indexes. Columns and indexes can be added and
  dropped after it is created (section 6); its name cannot change. A table lives in one
  partition; nothing joins tables across partitions.
- **A row** has an id, a `u64` from 1, unique in its table and never used again, and
  one value for each column. Its id is how every call names it.
- **A row has a version**: how many transactions have written it. The merge reads it
  to tell whether another commit wrote the row since a transaction began. You never
  set it.
- **An index** keeps a table's row ids in the order of their values in its columns,
  then by row id. A unique index refuses a second row with the same values; a key with
  a NULL in it is equal to no other.
- **All the rows of a table are in one record**, in row id order; each index is a record;
  a TEXT or BLOB value over 255 bytes is a record of its own. You never see these keys.
- **Every edit goes through the handle**, which logs what it did. `tables::Tx` reads
  like a `Snapshot` but is not an `Edit`: collections and raw edits cannot be mixed
  into a `tables` transaction.

## 2. Quick start

```rust
use db::magoi::{Error, LocalConfig, Magoi, TreeCaps};
use db::model::{self, tables};
use db::model::tables::{Column, Index, TableDef, Type, Value};

let config = LocalConfig {
    registry: model::registry(),
    ..LocalConfig::default()
};
let magoi = Magoi::local("data", config)?;
magoi.create_partition("shop", tables::KIND, TreeCaps::DEFAULT)?;
let db = tables::Db::new(&magoi.partition("shop")?)?;

let mut tx = db.begin()?;
let users = tx.create_table(&TableDef {
    name: "users",
    columns: &[
        Column::new("id", Type::Integer).not_null(),
        Column::new("name", Type::Text).collate("nocase"),
        Column::new("photo", Type::Blob),
    ],
    indexes: &[
        Index::primary("pk", &["id"]),
        Index::new("by_name", &["name"]).with_prefix(),
    ],
})?;
let ann = tx.insert(&users, &[Value::Integer(7), Value::text("Ann"), Value::Null])?;
tx.update(&users, ann, &[("name", Value::text("Anne"))])?;
tx.commit()?;

let view = db.view()?;
let users = view.table("users")?.expect("created above");
assert_eq!(
    view.get(&users, ann)?,
    Some(vec![Value::Integer(7), Value::text("Anne"), Value::Null])
);
let found: Vec<u64> = view
    .index_from(&users, "by_name", &[Value::text("ANNE")])?
    .collect::<Result<_, _>>()?;
assert_eq!(found, [ann]);
```

`model::registry()` registers `tables` with the library's collations. Without it the
partition gets `HeadOnly`, and every commit off the head is `Stale`.

## 3. The calls

Every call returns `magoi::Error`; the model's own refusals are a `tables::Error`
inside `magoi::Error::Model`, which `tables::Error::of(&err)` finds.

### The handle: `tables::Db`

| Call | What it does |
| --- | --- |
| `Db::new(&partition)` | A handle with the library's collations. Refuses a partition of another type (`WrongType`). |
| `partition()`, `collations()` | The partition, and the handle's collations. |
| `Db::with_collations(&partition, collations)` | A handle with your own collations (section 5). |
| `with_probe_cache(on)` | The same handle, whose transactions and views keep a cache of the rows their index searches read (section 9). Off by default. |
| `begin()`, `view()`, `view_at(index)` | A transaction on the head, a view of the head, a view of entry `index`. |
| `upload()` | Stores a BLOB as its bytes come, with no transaction open and none of it held in memory (section 4). |
| `reserve_ids(&table, n)` | Leases `n` row ids into the handle's cache now (section 7). |

`Db` is cheap to clone; clones share the cache of leased row ids.

### The errors: `tables::Error`

| Error | When |
| --- | --- |
| `WrongType` | `Db::new` on a partition of another type. |
| `TableExists`, `NoTable`, `TableChanged` | A name taken; no such table; a `Table` handle whose table's schema has changed since, or that names another table now. |
| `BadDefinition`, `DuplicateColumn`, `NoCollation`, `NoColumn`, `NoIndex` | A definition refused, or `update_rows` given a column twice; a column, collation or index that is not there. |
| `IndexExists` | An index's name that an index of the partition has, on any table (section 5). |
| `ColumnInUse { column, index }` | `drop_column` of a column the index names. |
| `BuildWithRows` | A transaction both built an index on a table of its base and wrote rows of it (section 6). |
| `ColumnCount`, `WrongValue`, `NotNull`, `RowTooLong` | Values that do not fit the schema or the row. `WrongValue` is also an upload or a reference in a key that an index is searched by. |
| `ValueTooLong { len, limit }` | A read of a value longer than the transaction loads whole (`set_most_loaded`). |
| `TooLongToIndex { len }` | A value over 64 MiB (`MAX_INDEXED`) written to a column an index names, or in a column an index was to be built on. |
| `NotStorable { column, why }` | An upload where one cannot be stored: in a column an index names, or made for another partition; or a reference given as a value. |
| `NoReference` | `open_stored` of another transaction's reference, or of one to a row written since. |
| `Duplicate { index, row }` | A unique index of the transaction's tree holds the key, for `row`. |
| `DuplicateRows { index, first, second }` | Two rows of a batch would hold one key of the unique index, at these positions in the batch, counted from 0: `second` is the first row whose key an earlier row would hold, and `first` the earliest of those. |
| `NoRow`, `RowTwice`, `LastVersion` | No such row; a batch that names a row twice; a row written 4 billion times. |
| `LeaseInDoubt` | A lease of row ids still in doubt at its last attempt. |
| `Interrupted` | Any call on a transaction that has ended, `commit` among them: an earlier call failed, or was stopped, part way through its edits (below). |
| `Uncovered` | `commit` found an edit its log does not cover: a bug in the handle. |
| `Malformed`, `Stored` | A record does not read as the model stores it. |

### A transaction: `tables::Tx`

| Call | What it does |
| --- | --- |
| `create_table(&def)` | Creates a table, and returns its `Table`. Refused if the name exists (`TableExists`), an index's name is one the partition has (`IndexExists`), or the definition is not one (`BadDefinition`, `DuplicateColumn`, `NoCollation`, `NoColumn`). |
| `load_table(&def, rows)` | Creates a table and fills it with `rows`, given ids 1, 2, 3 and so on, in one call, with no search: for bulk loads (section 7). Refused as `create_table` refuses (`IndexExists` among them, before a row is read), and as `insert` refuses a row; a key a unique index would hold twice is `Duplicate`, naming the first row. |
| `drop_table(name)` | Drops a table, every row and record with it. `NoTable` if there is none. |
| `add_column(&table, &column, &fill)` | Adds a column, and returns the table's new `Table`. `fill` is what it holds in rows written before it; `Value::Null` for none (section 6). |
| `drop_column(&table, name)` | Drops a column, and returns the new `Table`. `ColumnInUse` if an index names it. |
| `create_index(&table, &index)` | Builds an index from the table's rows, and returns the new `Table`. `IndexExists` for a name the partition has, `Duplicate` for a unique key the rows break, `BuildWithRows` (section 6). |
| `drop_index(&table, name)` | Drops an index, and returns the new `Table`. `NoIndex`. |
| `table(name)`, `tables()` | A table's handle, if it exists; every table's name. |
| `index_table(name)`, `index_names()` | The handle of the table that has the index of this name, if any; every index's name in the partition, in byte order. |
| `insert(&table, &values)` | Inserts a row of one value for each column, and returns its id. |
| `update(&table, row, &[(column, value)])` | Changes the named columns of a row; a column named twice takes the last value. `NoRow`, `NoColumn`. |
| `delete(&table, row)` | Deletes a row, and says whether it was there. |
| `insert_rows(&table, &rows)` | Inserts each of `rows`, a `Vec<Value>` each, and returns their ids in order: one call, checked whole. |
| `update_rows(&table, &columns, &rows)` | Changes the columns named `columns` of each of `rows`, each `(row, values)` with a value for each of `columns`: one call, checked whole. `NoColumn`, `DuplicateColumn`; `NoRow`, `RowTwice`, and `ColumnCount` for a row of the wrong number of values. |
| `delete_rows(&table, &rows)` | Deletes the rows of these ids: one call, checked whole. `NoRow` for a row the table lacks (where `delete` says `false`), `RowTwice`. |
| `get(&table, row)`, `rows(&table, from)` | A row's values; the rows from id `from` on, in id order. |
| `get_of(&table, &chosen, row)`, `rows_of(&table, &chosen, from)` | The same, each row the values of the columns `chosen` alone (`Table::choose`), in the order chosen: a large value of a column not chosen is not read (section 4). |
| `large(&table, row, column)` | A `Record` on a large value, to read part of it. Empty if the value is not large. |
| `open_stored(&blob)` | A `Record` on a value that `get_of` or `rows_of` gave by reference (section 4). |
| `set_most_loaded(most)` | Has reads refuse a value longer than `most` bytes (`ValueTooLong`), from its length alone. |
| `index_from(&table, index, &key)` | Row ids in the index's order from the first row whose values are not below `key`. |
| `index_range(&table, index, from, to)` | Row ids between two `Bound<&[Value]>`s (section 5). |
| `index_range_rev(&table, index, from, to)` | The same row ids, last to first: the index's order reversed, read backward in pieces of up to 4,096 bytes, each the one that ends where the last began. |
| `index_count(&table, index, from, to)` | How many row ids `index_range` gives for the same bounds, refused as it refuses: its two searches, and no slot read between them (section 5). |
| `index_entries(&table, index, from, to)`, `index_entries_rev(..)` | The row ids `index_range` (or `index_range_rev`) gives, each with its first column's value where the slot's prefix is the whole value, and no row read for an entry (section 5). |
| `index_len(&table, index)`, `index_at(&table, index, i)` | How many rows; the row id at position `i`. |
| `analyze(&table)` | Reads every row once and keeps the table's statistics, which it returns (section 5): its rows, and for each index how many values its first column has, its first two, and so on. Writes no row and no index. Refused as a read is (`NoTable`, `TableChanged`). |
| `analyze_all(&tables)` | `analyze` of each table, in order, every one read before any statistics are written. |
| `statistics(&table)` | The table's `Statistics` as the last analysis left them, this transaction's among them; `None` for a table never analysed. |
| `stoppable(&flag, f)`, `stop_flag()` | Runs `f` on the transaction, which the `magoi::StopFlag` `flag` can stop from another thread while `f` runs; the flag the transaction has, inside `f` (below). |
| `is_ended()` | Whether a call failed, or was stopped, part way through its edits: every later call is refused (`Interrupted`). |
| `commit()` | Writes the log and commits. A transaction that changed nothing sends nothing. It is never stopped. |
| `base()`, `db()` | The entry the transaction began from, and its handle. |

`insert` and `update` check the values against the schema (`ColumnCount`, `WrongValue`,
`NotNull`), the unique indexes against this transaction's tree (`Duplicate`, naming the
row that holds the key) and the row's length (`RowTooLong`), all before they change
anything: a refused call leaves the transaction as it was, and it can still commit.

**Batches.** `insert_rows`, `update_rows` and `delete_rows` do what the single calls do
for each row in turn, but check every row of the batch before the first edit, so a
refused batch changes nothing, whichever row was wrong. A unique key is checked as the
batch leaves the table, not row by row: rows of one `update_rows` may shift their keys
(each key one up) or swap them, in any order, and a key a row of the batch leaves may be
taken by another. A new key that a row keeping its key holds is `Duplicate`, naming that
row; one that two rows of the batch would take is `DuplicateRows`, naming their
positions in the batch. A batch writes what the same rows written one call at a time
write, record for record, and an empty batch checks the handle and edits nothing. The
batch is held in memory until the call ends.

**A call that fails part way ends the transaction**: one that failed after it began to edit
(a block could not be read, say) may have left part of itself, so every later call on the
transaction is refused, reads and `commit` too (`Interrupted`), and `is_ended()` is true.
Drop it and start again.

**Stopping a call.** A call in `stoppable` fails with
`magoi::Error::Tree(BTreeError::Stopped)` once another thread sets the flag. If it had not
begun to edit, it changed nothing and took no row id, and the transaction goes on;
otherwise the transaction has ended, as after any failure part way. A lease of row ids
(section 7) and a commit are not stopped.

```rust
use db::magoi::{BTreeError, StopFlag, StopReason};

let mut tx = db.begin()?;
let users = tx.table("users")?.expect("made above");
let flag = StopFlag::new();
flag.stop(StopReason::Cancelled); // From any thread, at any time.
match tx.stoppable(&flag, |tx| tx.analyze(&users)) {
    Err(Error::Tree(BTreeError::Stopped)) if tx.is_ended() => { /* begin again */ }
    Err(Error::Tree(BTreeError::Stopped)) => { /* tx can go on */ }
    other => drop(other?),
}
assert!(!tx.is_ended());
```

### A view: `tables::View`

`table`, `tables`, `index_table`, `index_names`, `get`, `rows`, `get_of`, `rows_of`,
`large`, `open_stored`, `index_from`, `index_range`, `index_range_rev`, `index_entries`,
`index_entries_rev`, `index_count`, `index_len`, `index_at`, `statistics` and `head`, as
on a transaction.

### Definitions and values

| Item | What it is |
| --- | --- |
| `TableDef { name, columns, indexes }` | A table to create. Names of tables, columns and indexes are 1 to 255 bytes. |
| `Column::new(name, ty)` | A nullable column; `.not_null()`, and for TEXT `.collate(name)` (`"binary"` unless you say). |
| `Index::new(name, &columns)` | An index on one or more columns; `.unique()`, `.with_prefix()`, `.without_prefix()`. |
| `Index::primary(name, &columns)` | The table's primary key: unique, its columns not nullable, marked a constraint's. At most one a table. |
| `Index::unique_key(name, &columns)` | A unique key: unique as `.unique()` makes an index, and marked a constraint's. |
| `Type` | `Integer` (`i64`), `Real` (`f64`), `Text`, `Blob`, `Boolean`. |
| `Value` | `Null`, `Integer`, `Real`, `Boolean`, `Text`, `Blob`; `Value::text(..)`, `Value::blob(..)`. Two REALs are equal if their bits are: NaN equals NaN, `0.0` is not `-0.0`. And `Stored`, a BLOB whose bytes are not in memory: an upload to be stored (`Value::upload(uploaded)`), or a reference a read gave (section 4). |
| `Table` | A table's handle: `id`, `name`, `columns`, `indexes`, `index_by_id`, `column_id`, `search_reads(index, columns)`, what a search of an index reads of the rows, and `entry_value(index)`, whether its entries give their first value (section 5); `choose(&columns)`, columns for `get_of` and `rows_of` (section 4). Cheap to clone. |
| `Chosen` | Live columns of one table chosen by name (`Table::choose`): `NoColumn` for a name no live column has; a column named twice is read twice, and none chosen reads whether the row is there. A `Chosen` of another table or another schema is refused `TableChanged`. `.by_reference(&columns)` has the large values of those BLOB columns among them given by reference. |
| `SearchReads` | What `search_reads` answers: `None`, `AmongOneValue` or `Every` (section 5). |
| `Statistics` | What an analysis found of a table: `rows()`, and `values(index)`, how many values the index's first column had, its first two together, and so on, one number a column (`None` for an index the analysis did not see). |

A `Table` is read from one version of the partition. Every call, read or write,
checks that the table is in the transaction's or view's tree as the handle has it: a
table dropped since is `NoTable`, and one whose schema has changed since, or whose id
now names another table, is `TableChanged`. The first call on a table reads its schema;
the rest compare it.

## 4. Rows and values

- **A row's stored length is at most 1,024 bytes** (`tables::MAX_ROW`): the id, the
  version, how many columns it was written with, a bit for each column's NULL, and the
  values. A TEXT or BLOB value over 255
  bytes (`tables::INLINE_MAX`) is stored in a record of its own, and if the row is
  still too long its longest strings are moved out too. A row that does not fit with
  every string moved out is refused `RowTooLong`. In practice that takes about a
  hundred large INTEGER columns.
- **A table has at most 4,024 columns over its life**, dropped ones counted, and its
  smallest row must fit: NULL in each column that allows it, and the shortest value of
  its type in each NOT NULL column (an INTEGER or a BOOLEAN takes a byte, a REAL 8, an
  empty string 1). A definition that fails either is refused `BadDefinition`; at most
  895 NOT NULL BOOLEAN columns, for example.
- **A large value is read whole** by `get` and `rows`, and in part through `large`, a
  `Record` that seeks and reads.
- **A value larger than memory.** `upload` stores a BLOB as it comes, and `Value::upload`
  makes it a value of any number of rows, for any transaction of the partition, run again
  after a conflict among them: the row is pointed at the bytes stored, and none is copied.
  Reading it back, a `Chosen` gives it by reference, and `open_stored` is a `Record` on it,
  until the transaction writes the row again or ends:

  ```rust
  use std::io::Read;

  let mut upload = db.upload();
  for piece in [vec![7; 1 << 20], vec![8; 1 << 20]] {
      upload.append(&piece)?;             // as it comes, with no transaction open
  }
  let data = Value::upload(upload.finish()?);

  let mut tx = db.begin()?;
  let files = tx.create_table(&TableDef {
      name: "files",
      columns: &[Column::new("name", Type::Text), Column::new("data", Type::Blob)],
      indexes: &[],
  })?;
  let id = tx.insert(&files, &[Value::text("a"), data])?;
  tx.commit()?;

  let view = db.view()?;
  let by_reference = files.choose(&["data"])?.by_reference(&["data"])?;
  let row = view.get_of(&files, &by_reference, id)?.expect("inserted above");
  let Value::Stored(blob) = &row[0] else { panic!("a large value") };
  assert_eq!(blob.len(), 2 << 20);
  let mut first = [0; 4];
  view.open_stored(blob)?.read_exact(&mut first)?;
  assert_eq!(first, [7; 4]);
  ```

  It is stored in no column an index names, since an index's values are read whole. An upload
  never stored is seen by no one, and its blocks stay on disk.
- **Only the columns chosen.** `get_of` and `rows_of` read a row's values of the columns a
  `Chosen` names, in that order. The row's entry is read whole, but a value of a column not
  chosen is passed over, not made a `Value`, and a large one's record is not read:

  ```rust
  let names = users.choose(&["name", "id"])?;
  assert_eq!(
      view.get_of(&users, &names, ann)?,
      Some(vec![Value::text("Anne"), Value::Integer(7)])
  );
  ```

  A column added since a row was written reads its fill value, as `get` gives it. A
  `Chosen` holds the schema it was made of: after a change of schema, choose again from
  the new `Table`.
- **NULL and the empty string are different values.**
- **An INTEGER takes 1 to 10 bytes**, small magnitudes fewest; REAL takes 8 and BOOLEAN
  1.

## 5. Indexes

**The order of values**: NULL first; INTEGER and REAL as numbers (REAL by
`f64::total_cmp`); BOOLEAN false first; TEXT by the column's collation; BLOB as bytes.
Rows equal in every column of the index are in row id order.
`Collations::compare(collation, a, b)` gives that order for two values of one type, TEXT
by the collation of that name (as bytes with `None`): `None` for two types, for a
collation the set lacks, or for an upload or a reference. The SQL layer compares values
with it, so that a comparison and an index agree ([`sql.md`](sql.md), section 5.3).

**Two forms of slot.** A slot holds a row id, and in an index with a prefix, 8 bytes of
the first column's value before it:

| First column | Its index |
| --- | --- |
| INTEGER, REAL, BOOLEAN | Has the prefix, which is the whole value, unless `.without_prefix()`. Comparisons need no row: the cheapest index there is. |
| TEXT | No prefix unless `.with_prefix()`, which gives the collation's prefix (for `"binary"` the first 8 bytes, for `"nocase"` the first 8 in ASCII lower case). |
| BLOB | No prefix unless `.with_prefix()`: the first 8 bytes. |

Without a prefix, every comparison of a search reads a row, and a search of a million
rows makes about 20. Give TEXT whose values differ in their first 8 bytes a prefix.
TEXT whose values share their first 8 bytes (`U0000000001`, `U0000000002`) gains
nothing from one.

**Reads.** A key is the values of the index's first columns, one or more:

```rust
use std::ops::Bound;

// Rows whose `name` is from "B" up to, not including, "D".
let ids: Vec<u64> = view
    .index_range(
        &users,
        "by_name",
        Bound::Included(&[Value::text("B")]),
        Bound::Excluded(&[Value::text("D")]),
    )?
    .collect::<Result<_, _>>()?;
```

`Included(k)` as the start begins at the first row holding `k`, and `Excluded(k)` after
the last; as the end, `Included(k)` ends after the last row holding `k`, and
`Excluded(k)` before the first. `index_from(t, i, &k)` is `Included(k)` to the end, and
an empty key is every row. `index_range_rev` takes the same bounds with the same
meaning and gives the same ids last to first, rows that tie in the index's columns in
descending row id order: for the last rows of a range it reads one piece, where
`index_range` would read every slot before them.

**A count of a range.** `index_count(t, i, from, to)` takes the same bounds and answers
how many ids `index_range` would give, without reading them: one search for each bounded
end (none for `Unbounded`), and the difference of the two positions. Bounds that cross
count 0. A search compares slots with the key, and reads a slot's row where its prefix
does not decide: never for an index whose one column is INTEGER, REAL or BOOLEAN with a
prefix and a key that is not NULL; otherwise the rows its last turns compare with (TEXT
past 8 bytes, a key of several columns, a NULL). With the cache of probed rows on, a
read of the same range then finds those rows there. A count is a read: it writes
nothing and the commit carries nothing of it.

**An entry's first value.** `index_entries(t, i, from, to)` gives what `index_range`
gives, each id with the value of the index's first column where its slot's prefix is the
whole value, and reads no row for an entry (the searches of its bounds read rows as
`index_count`'s do): in an index with a prefix whose first column is INTEGER, REAL or
BOOLEAN (`t.entry_value(i)` says so). Three values share the prefix of all zeros
with NULL: the lowest INTEGER and one REAL (a NaN), whose entries give `None`, so that
the row says which; on BOOLEAN all zeros is always NULL. Any other index gives `None` for
every entry. `index_entries_rev` gives the same last to first:

```rust
// The users whose `id` is 5 or more, each row id with its `id`, no row read for one.
let ids: Vec<(u64, Option<Value>)> = view
    .index_entries(&users, "pk", Bound::Included(&[Value::Integer(5)]), Bound::Unbounded)?
    .collect::<Result<_, _>>()?;
assert_eq!(ids, [(ann, Some(Value::Integer(7)))]);
```

**What a search reads.** `table.search_reads(index, columns)` says, from the index's
stored definition, which rows a search of a key of its first `columns` columns reads, by
the rules above: `SearchReads::None` for an empty key, or in an index with a prefix whose
first column is INTEGER, REAL or BOOLEAN for a key of that column alone (the prefix
settles every comparison); `AmongOneValue` in an index with a prefix and a key past its
first column, or a TEXT or BLOB first column (a row at each step among the slots whose
prefixes are the key's, about those of one value of the first column); and `Every` in an
index without a prefix (a row at every step, about `log2` of the index's length). `None`
for an index the table lacks. A key whose first value is a NULL or the lowest INTEGER,
whose prefix is all zeros, reads rows where this says none. The SQL layer prices a search
by it ([`sql.md`](sql.md), section 4).

**Statistics.** `analyze(t)` reads every row of the table once, as the transaction sees
it, and keeps in a record of the table's own its rows and, for each index the handle can
open, how many values its first column has, its first two together, and so on: two
keys are one value where the index's order makes them equal (TEXT by the column's
collation, a NULL equal to a NULL). Each number is at least the one before it and at most
the rows; all are 0 for an empty table. An index whose collation the handle lacks gets
none. The analysis holds every row's values in the columns an index names in memory, large
values among them, for the length of the call. **Statistics age**: no insert, update or
delete writes them, and a change of schema leaves them (an index built since has none
until the table is analysed again, and a dropped one's are left out when read), so they are
as the last analysis left them; `drop_table` takes them with the table. The SQL layer's
`ANALYZE` runs this, and its planner reads them ([`sql.md`](sql.md)). The commit carries an
entry for the record, and the merge never refuses over it (section 8).

**An index's name is unique in the partition**, not only in its table: `create_table`,
`load_table` and `create_index` refuse a name any index has (`IndexExists`), before
they change anything. `index_table(name)` finds the table that has an index, and
`index_names()` gives every index's name. Names are matched byte for byte.

**The constraint mark.** `is_constraint()` says that a key constraint made the index:
true for `Index::primary` and `Index::unique_key`, false for an index made unique with
`.unique()`. The model enforces nothing by it, and `drop_index` drops a marked index as
any other; the SQL layer refuses `DROP INDEX` of one ([`sql.md`](sql.md)).

**Unique keys** are checked at each call against the transaction's tree, and again in
the merge against the head. Make changes in an order that keeps them at each call: to
swap two rows' keys, move one to a free key first.

**Collations** are found by name in the handle's `Collations`, and the partition
servers must have the same set, since the merge keeps indexes in order with them:

```rust
use db::model::tables::Collations;

let collations = Collations::new().with("reverse", |a: &str, b: &str| b.cmp(a));
let mut config = LocalConfig::default();
tables::register_with(&mut config.registry, collations.clone());
// ... Magoi::local(dir, config), then:
let db = tables::Db::with_collations(&partition, collations)?;
```

`tables::register_with` registers the merge function, `tables::Tables`, with a set of
collations. To set it up further, build it and register it yourself:
`Tables::new(collations).with_probe_cache(true).register(&mut config.registry)` gives
each merge a cache of probed rows (section 9).

`Collations::with_prefix(name, order, prefix)` adds one with a prefix function, whose
results must order as the strings do. A collation's order, and its prefix, must never
change once an index uses it: nothing can check it, and an index sorted one way and
searched another gives wrong answers. A handle or a server without a collation an index
uses refuses to use the index (`NoCollation`, or a conflict with no detail).

`Collations::compare_text(name, a, b)` gives a collation's order of two strings, as
`compare` does for two TEXT values, without the values (`None` for a name the set
lacks). **An end function**, optional as the prefix function is, lets the SQL layer read
a `LIKE` pattern's stem, its characters before the first wildcard, as one range of an
index ([`sql.md`](sql.md), section 4): `.with_stem_end(name, f)` gives the collation
already under `name` one (it panics if the set lacks the name), and `stem_end(name,
stem)` reads it: `Some(Some(end))`, `Some(None)` for a stem with no end, `None` for a
collation with no end function or a name the set lacks. Its contract is the collation's author's to keep, and
nothing can check it: a string *begins with* a stem when its first characters are each
equal to the stem's, compared as strings of one character in the collation; every
string that begins with the stem must be at or above it in the collation's order, and
below `f(stem)` where that gives a string (`None` saying no string is above them all).
The range may hold other strings; it may lose none. `"binary"`'s steps the stem's last
character to the next code point, the surrogates passed over, and drops a last U+10FFFF
to step the one before; `"nocase"`'s does the same to the stem in ASCII lower case, so
its range can hold a few strings more (that of `@` holds those that begin with `[` to
`` ` ``). `with` and `with_prefix` leave a collation with no end function, so a `LIKE`
on a column of it runs by its filter alone.

## 6. Changing a schema

Four calls on a transaction change a table's schema. Each returns the table's new
`Table`, and the handle given is refused from then on (`TableChanged`):

```rust
let mut tx = db.begin()?;
let users = tx.table("users")?.expect("made earlier");
let email = Column::new("email", Type::Text).not_null();
let users = tx.add_column(&users, &email, &Value::text(""))?; // the fill value
let users = tx.create_index(&users, &Index::new("by_email", &["email"]))?;
let users = tx.drop_index(&users, "by_name")?;
let users = tx.drop_column(&users, "photo")?;
tx.commit()?;
```

Through SQL, `ALTER TABLE ... ADD [COLUMN]` runs `add_column`, its `DEFAULT` the fill
value, and `ALTER TABLE ... DROP [COLUMN]` runs `drop_column` ([`sql.md`](sql.md),
section 4).

- **No row is written.** Each row says how many columns it was written with. A column
  added later reads, in a row written before it, its **fill value**: what
  `add_column` was given, kept in the schema and never changed. `Value::Null` gives
  none, and the column reads NULL there; a NOT NULL column needs one. A fill value is
  not a default: `insert` still takes a value for every column. A TEXT or BLOB fill
  value is at most 255 bytes. A row written again holds the fill value itself.
- **A dropped column keeps its place** for the life of the table, so the 4,024 columns
  of section 4 count every column ever added. Its name can be given to a new column.
  Its values stay in each row, and its large values' records with them, until the row
  is next written or deleted: dropping a column writes nothing of the rows, and frees
  nothing.
- **A column an index names cannot be dropped** (`ColumnInUse`): drop the index first.
  The last column cannot be dropped.
- **Building an index is the client's cost.** `create_index` reads every row of the
  transaction's tree and sorts the keys in memory; a unique key the rows break is
  refused (`Duplicate`). The merge takes the index whole if nobody wrote the table
  meanwhile, and otherwise brings it in line with the rows other commits wrote since
  the transaction began (the *catch-up*).
- **A transaction that builds an index on a table it did not create writes no rows of
  that table**, before the build or after: the second call is refused
  `BuildWithRows`. Write the rows in another transaction. A table created in the same
  transaction takes rows and builds alike.
- **Every change of schema conflicts with every other**, on any table: a
  `create_table`, `load_table`, `drop_table` or any of the four calls, committed since
  a transaction began, makes its own change of schema a serialization failure of the
  catalog (`Rejection::Serialization { table: 0, .. }`), or, for a `drop_table` of a table
  that was altered or dropped, of that table (row 0). Run it again.
- **A transaction that wrote rows of a table whose schema changed since it began** is a
  serialization failure of the table (row 0). Run again, it must fetch the table again:
  its old `Table` is refused at the first call (`TableChanged`), which is not a
  rejection and is not worth another attempt.

**The catch-up's limits.** The merge reads the log of each entry committed since the
build's transaction began, to find the rows they changed, and fixes only those: two
row reads and up to two index searches each. A build is a serialization failure of its
table, with nothing committed, if more than 4,096 entries were committed meanwhile, or
the rows they changed are more than 512 for an index with a prefix in its slots or 32
for one without (`tables::CATCH_UP_ROWS`, `CATCH_UP_ROWS_PLAIN`, and the partition
server's `max_between`). The limits are the whole commit's: indexes built in one
transaction, on one table or several, share them, each changed row spending 1/512 of
them in an index with a prefix and 1/32 in one without. And the merge reads at most
16 MiB of those entries' logs (`tables::CATCH_UP_LOG_BYTES`), whatever tables they
wrote: a commit meanwhile that wrote many rows of any table can make a build fail. So can a
value over 64 MiB stored meanwhile in an indexed column, for which the build run again is refused
(`TooLongToIndex`). A build that keeps losing on a busy table has no other way
through yet: build it when the table is quiet, or with a prefix. Each try is a whole
build again, and a base more than an hour old is refused `BaseTooOld` whatever the
catch-up does.

Both begin from the same head; A commits first, then B:

| A does | B does | B's commit |
| --- | --- | --- |
| Adds a column to `t` | Inserts into `t` | Serialization failure, table `t`; run again with the table fetched again, it goes through |
| Inserts into `t` | Adds a column to `t` | Merged; A's row reads the fill value |
| Inserts into `t` | Drops a column or an index of `t` | Merged |
| Inserts into `u` | Builds an index on `t` | Merged; the index is taken whole |
| Inserts, updates or deletes rows of `t` | Builds an index on `t` | Merged; the index is caught up |
| Inserts a row with a key another row has | Builds a unique index on that key | Constraint violation, the index and A's row |
| Writes more rows of `t` than the limit | Builds an index on `t` | Serialization failure, table `t` |
| Builds an index on `t` | Inserts into `t` | Serialization failure, table `t` |
| Creates `x`, drops a table, or alters any table | Alters `t`, or creates or drops a table | Serialization failure, the catalog (a drop of `t` after an alter or a drop of `t`: table `t`) |
| Builds index `i` on `t` | Builds index `i` on `u` | Serialization failure, the catalog; run again, `IndexExists` |
| Alters `t` | Leases ids of `t` | Merged |

## 7. Row ids

An insert takes its id from the handle's cache. When the cache is empty, the insert
first **leases** a run of 256 ids, in a commit of its own that moves the head; the
transaction's own commit is then merged after it, which costs little when nobody else
wrote its tables (section 8).

- **Ids are unique and never used again, not dense**: ids left in a cache when the
  process stops, or taken by a transaction that was dropped, are skipped.
- **`db.reserve_ids(&table, n)`** leases ahead of time, for a transaction that should be
  accepted on the head.
- **A table created in a transaction** takes ids from its own counter until it is
  committed, with no lease.
- **`insert_rows`** takes all its ids after its checks; when the cache runs out part
  way, one lease of the larger of 256 and the ids still lacking fills it, so a batch
  makes one lease commit at most, unless another user of the handle's cache takes ids
  meanwhile. A refused batch takes no id: if the lease fails (`LeaseInDoubt` among
  others), the ids it took go back to the cache.
- **`load_table`** fills a new table in one call, writing the records whole, sorted in
  memory: 4 to 8 seconds a table of a million rows on the second machine, where
  inserts one by one into an index without a prefix would take hours. It holds every
  row's stored entry and its index keys in memory until it is done.

## 8. Commits at the same time

A commit built on the head is accepted. Otherwise the merge replays what it did on the
head, table by table:

- **A table the head left alone is taken whole**, with no row read.
- **A table the head also wrote is merged row by row**: each row the commit wrote must
  still have the version it read (or still be absent, for an insert), and each unique
  key it wrote must be free on the head.
- **Creating and dropping tables** go through only if no other commit changed the
  catalog or any schema meanwhile, and a drop only if nobody wrote the table. Changes
  of schema are in section 6.

Both begin from the same head; A commits first, then B:

| A does | B does | B's commit |
| --- | --- | --- |
| Inserts into `t` | Inserts into `t` | Merged |
| Inserts into `t` | Inserts into `u` | Merged, whole |
| Updates row 1 | Updates row 2 | Merged |
| Updates row 1 | Updates row 1, another column | Serialization failure, row 1 |
| Updates row 1, then back in a later commit | Updates row 1 | Serialization failure, row 1 |
| Deletes row 1 | Updates row 1 | Serialization failure, row 1 |
| Inserts unique key `k` | Inserts unique key `k` | Constraint violation |
| Deletes the row with key `k` | Inserts a row with key `k` | Refused at B's `insert`: B's tree still has A's row |
| Updates row 1 | Only reads row 1, updates row 2 | Merged: reads are not checked |
| Creates table `x` | Creates table `y` | Serialization failure; run again, it goes through |
| Creates table `x` | Inserts into `t` | Merged |
| Drops `t` | Inserts into `t` | Serialization failure |
| Inserts into `t` | Analyses `t` | Merged: B's statistics taken, of the rows B saw |
| Analyses `t` | Analyses `t` | Merged: A's statistics stay, and B's entry is dropped |
| Drops `t` | Analyses `t` | Merged: nothing of B's analysis is kept |

The merge never refuses over statistics: a statistic is a guess either way, and B's is
taken where the head left the table's record as B's base had it, a table created and
analysed in one transaction among them.

A rejection is `Error::Rejected` with `CommitRejection::Conflict(detail)`;
`tables::Rejection::of(&err)` reads it:

- `Rejection::Serialization { table, row }`: another commit wrote what this one relied
  on (the row; the table itself if `row` is 0; the catalog if `table` is 0). Running
  the transaction again on the new head can cure it.
- `Rejection::Constraint { table, index, row }`: a unique index holds the key this
  commit wrote for `row`, for another row. Running it again gives it again.
  `Table::index_by_id(index)` is that index's definition, with its name.

`Rejection::decode(&detail)` reads a detail on its own.

**`tables::worth_another_attempt(&reason)`**, not the model library's, decides a
commit loop: yes for a serialization failure, `BaseTooOld` and `Stale`, no for a
constraint violation.

```rust
use db::magoi::Head;
use db::model::Backoff;

fn with_retries<T>(
    db: &tables::Db,
    mut f: impl FnMut(&mut tables::Tx) -> Result<T, Error>,
) -> Result<(T, Head), Error> {
    let backoff = Backoff::default();
    let mut attempt = 0;
    loop {
        attempt += 1;
        let mut tx = db.begin()?;
        let value = f(&mut tx)?;
        let result = match tx.commit() {
            Err(Error::InDoubt(pending)) => db.partition().resume(pending),
            other => other,
        };
        match result {
            Ok(head) => return Ok((value, head)),
            Err(Error::Rejected { reason, .. })
                if backoff.another_after(attempt) && tables::worth_another_attempt(&reason) =>
            {
                backoff.wait(db.partition(), attempt);
            }
            Err(err) => return Err(err),
        }
    }
}
```

A commit in doubt is resumed, never run again, as [`transactions.md`](transactions.md)
says. A lease that ends in doubt is made again (a run of ids is wasted, nothing
more); an insert whose lease is still in doubt at its last attempt fails
`tables::Error::LeaseInDoubt`, and nothing of the transaction was sent, so it can be
run again.

**The merge runs on the partition's one worker, one commit at a time.** On the second
machine, with syncing on, one writer committed about 87 changes a second; four and
eight writers on one table of 100,000 rows, almost every commit merged, 56 to 63
between them. A commit too large to merge within the worker's time limit (30 seconds) ends in
doubt instead of being added.

## 9. What a call costs

Measured on the second machine (an older laptop), with the default settings (a 16 MiB
block client cache, a 64 MiB tree memory budget) and syncing on, medians; a range is
the spread of four runs, given where they differ by more than a tenth:

| Call | 10,000 rows | 100,000 | 1,000,000 |
| --- | --- | --- | --- |
| A row by id | 16 to 43 µs | 30 µs | 0.60 to 0.67 ms |
| An insert, no index | 46 to 65 µs | 24 to 99 µs | 135 µs |
| An index read, INTEGER with its prefix | 12 to 54 µs | 21 to 87 µs | 170 µs |
| An index read, TEXT with a prefix | 33 to 141 µs | 215 µs | 1.2 to 5.3 ms |
| An index read, TEXT without | 290 µs | 470 µs | 46 to 51 ms |
| An insert into an INTEGER index with its prefix | 61 to 83 µs | 85 to 130 µs | 290 to 325 µs |
| An insert into a TEXT index without a prefix | 240 µs | 425 µs | 15 to 51 ms |
| A commit of one insert | 6 to 7 ms | 7 to 8 ms | 17 ms |

The cheapest calls vary from run to run by up to four and a half times on this machine,
and earlier runs measured some of them lower (an insert with no index at 15 µs into
10,000 rows), so read a cell as its order of magnitude.

A batch call makes the searches and edits of its rows written one call at a time, and a
check of each unique key's new values against each other, sorted in memory; it has not
been measured apart.

At a million rows a table's records outgrow the block client's cache, and every row an
index search reads is a read from a block server: an index without a prefix costs tens
of milliseconds a call. The cache of probed rows (`with_probe_cache(true)`) saves the
reads that searches in one transaction or view repeat. With it, reads and inserts on the
indexes that read rows were 1.5 to 2 times faster at 10,000 and 100,000 rows, and the
run without it after it came back to the first; but the same measurement on an index
that reads no rows, where the cache can do nothing, once moved by as much, so take it as
likely, not shown. At a million rows the runs vary too much to say, and the cache
cannot help one insert a transaction.

**Changes of schema.** `add_column`, `drop_column` and `drop_index` write the schema
and nothing of the rows, whatever the table's size. Building an index, on the same
machine, of an INTEGER column with its prefix and of a TEXT column without one:

| Rows | The build (the call) | Its commit, alone | Its commit beside a writer |
| --- | --- | --- | --- |
| 10,000 | 26 / 17 ms | 18 / 13 ms | 176 ms (500 rows changed) / 70 ms (30 rows) |
| 100,000 | 155 / 398 ms | 49 / 26 ms | 772 ms / 261 ms |
| 1,000,000 | 1.9 / 2.9 s | 430 / 182 ms | 2.5 s / 1.0 s |

The commit beside a writer is the catch-up of the rows the writer changed meanwhile,
on the partition's worker, where every other commit waits for it: at a million rows
about 4 ms a changed row with a prefix and 28 ms without. The limits of section 6 keep
it to a few seconds.

**An analysis** (`analyze`), on the same machine, of a table of five INTEGER indexes: 113
to 160 ms at 100,000 rows and 2.0 to 2.1 s at 1,000,000, about three rows walked a row; its
commit 5 ms whatever the table's size, one record written. The values it holds while it
runs come to about 190 bytes a row for five INTEGER columns, by their sizes (183 MiB at a
million rows; a TEXT or BLOB value's bytes besides); the process's memory was not seen to
grow by them (the heap a load had freed took them, it is likely), so give it that much
room.

**Reads against a walk** (`docs/sql-heuristics-plan.md`, its part five), on the same
machine, each in rows walked of the table measured (a row walked 0.42 to 0.73 µs), fresh
(a transaction's first reads of the table): a row by id, ids spread in id order, 56 to 61
at 100,000 rows, 64 to 72 at 300,000, 50 to 225 at 1,000,000 and 62 to 225 at 3,000,000,
dearer as the ids thin, so that spread ids cross one walk at about 1 in 58 to 1 in 107; a
row at random 14 to 22 at 1,000 rows, 58 to 99 at 100,000, 530 to 720 at 1,000,000 and
1,100 to 4,100 at 3,000,000, past the block client's 16 MiB cache; a search of an INTEGER
index with its prefix 11 at 1,000 rows, 68 to 84 at 100,000 and 99 to 164 at 1,000,000, its
`index_count` 0.45 to 0.85 of it; a search of a TEXT index without a prefix 289 at 1,000
rows, about 2,000 at 100,000 and 15,000 at 1,000,000, one row read at each of its
`ceil(log2 n)` steps, and its count about one search; and holding a row in memory 0.18
to 0.31, trying one held row against another 0.19 to 0.29.

## 10. What it does not do

- Joins, aggregates or sorting beyond an index's order, in the model's own calls.
  `db::sql` runs the schema statements, writes on one table, and queries with
  expressions, joins of several tables (each later table looked up through an index or
  held), aggregates, `GROUP BY`, `HAVING`, `DISTINCT`, `ORDER BY` and `LIMIT`, each
  table read through an index its planner picks, several, or by a scan, the columns it
  names alone ([`sql.md`](sql.md)).
- Renaming a table, a column or an index; changing a column's type or collation;
  dropping a column with its indexes in one call.
- Reclaiming a dropped column's space: its values stay until each row is written again.
- Foreign keys, CHECK constraints, defaults (a fill value is not one).
- Indexes in descending order, or on part of a value.
- Checked reads: two transactions can each read what the other writes and both be
  added (write skew), and a row inserted after a transaction began is not seen
  (a phantom). A transaction that must guard a row writes it.
- Merging changes to different columns of one row: the row is the unit of conflict.
- Streaming a large TEXT value in: `upload` is for a BLOB.
- Reclaiming the space of dropped tables or old versions.

## 11. Rules to keep

1. Create the partition with `tables::KIND`, and pass `model::registry()` (or your
   registry with `tables::register_with`, and the same `Collations` on the handle).
2. Use `tables::worth_another_attempt` in a commit loop, so that a constraint violation
   is not run again.
3. After a rejection, read rows and ids again in the new transaction, and fetch each
   `Table` again inside the loop: a change of schema committed meanwhile makes the old
   handle refused (`TableChanged`).
4. Give an index on TEXT a prefix when its values differ in their first 8 bytes; never
   when they share them.
5. Change unique keys in an order that keeps them unique at each call.
6. Use `reserve_ids` before a transaction that must be accepted on the head, and
   `load_table` to fill a new table with many rows.
7. Never change a collation's order or prefix once an index uses it, and give the
   partition servers the same collations as the handles.
8. Build an index in a transaction that writes no rows of its table, when the table
   is quiet if it can be, and give it a prefix where section 5 says to: a build caught
   up beside many writers can fail every time.
9. Drop a column's indexes before the column. A dropped column's bytes stay stored.
