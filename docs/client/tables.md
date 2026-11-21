# Client guide: tables

`db::model::tables` is the second data model of the library, the type `"tables"`: named
tables of typed rows in one partition, with a schema, indexes and unique keys, whose
commits made at the same time merge row by row. It is the foundation for a relational
database, without the SQL: there is no query language, planner, join or expression,
only the calls below. Everything in [`introduction.md`](introduction.md) about systems,
partitions, views and commits in doubt holds for it; this file says what is its own.

The rustdoc in `src/model/tables.rs` and `src/model/tables/` is the reference for each
call. `docs/table-model-plan.md` is the design, with the measurements.

Every snippet here was compiled and run as written on a local system on 21 November
2026. The rows of the two-client table in section 7 are run by the tests in
`src/model/tables/tests/`, on a simulated cluster. Not run: a lease that ends in
doubt, a merge that passes its time limit, and loading a million rows by inserts (the
"hours" in section 6 is worked out from the measured cost of one insert).

## 1. The model

- **A table** has a name, columns and indexes, all fixed when it is created. A table
  lives in one partition; nothing joins tables across partitions.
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
| `with_probe_cache(on)` | The same handle, whose transactions and views keep a cache of the rows their index searches read (section 8). Off by default. |
| `begin()`, `view()`, `view_at(index)` | A transaction on the head, a view of the head, a view of entry `index`. |
| `reserve_ids(&table, n)` | Leases `n` row ids into the handle's cache now (section 6). |

`Db` is cheap to clone; clones share the cache of leased row ids.

### The errors: `tables::Error`

| Error | When |
| --- | --- |
| `WrongType` | `Db::new` on a partition of another type. |
| `TableExists`, `NoTable`, `TableChanged` | A name taken; no such table; a `Table` handle that names another table now. |
| `BadDefinition`, `DuplicateColumn`, `NoCollation`, `NoColumn`, `NoIndex` | A definition refused; a column, collation or index that is not there. |
| `ColumnCount`, `WrongValue`, `NotNull`, `RowTooLong` | Values that do not fit the schema or the row. |
| `Duplicate { index, row }` | A unique index of the transaction's tree holds the key, for `row`. |
| `NoRow`, `LastVersion` | No such row; a row written 4 billion times. |
| `LeaseInDoubt` | A lease of row ids still in doubt at its last attempt. |
| `Interrupted` | `commit` after a call failed part way. |
| `Uncovered` | `commit` found an edit its log does not cover: a bug in the handle. |
| `Malformed`, `Stored` | A record does not read as the model stores it. |

### A transaction: `tables::Tx`

| Call | What it does |
| --- | --- |
| `create_table(&def)` | Creates a table, and returns its `Table`. Refused if the name exists (`TableExists`) or the definition is not one (`BadDefinition`, `DuplicateColumn`, `NoCollation`, `NoColumn`). |
| `load_table(&def, rows)` | Creates a table and fills it with `rows`, given ids 1, 2, 3 and so on, in one call, with no search: for bulk loads (section 6). |
| `drop_table(name)` | Drops a table, every row and record with it. `NoTable` if there is none. |
| `table(name)`, `tables()` | A table's handle, if it exists; every table's name. |
| `insert(&table, &values)` | Inserts a row of one value for each column, and returns its id. |
| `update(&table, row, &[(column, value)])` | Changes the named columns of a row. `NoRow`, `NoColumn`. |
| `delete(&table, row)` | Deletes a row, and says whether it was there. |
| `get(&table, row)`, `rows(&table, from)` | A row's values; the rows from id `from` on, in id order. |
| `large(&table, row, column)` | A `Record` on a large value, to read part of it. Empty if the value is not large. |
| `index_from(&table, index, &key)` | Row ids in the index's order from the first row whose values are not below `key`. |
| `index_range(&table, index, from, to)` | Row ids between two `Bound<&[Value]>`s (section 5). |
| `index_len(&table, index)`, `index_at(&table, index, i)` | How many rows; the row id at position `i`. |
| `commit()` | Writes the log and commits. A transaction that changed nothing sends nothing. |
| `base()`, `db()` | The entry the transaction began from, and its handle. |

`insert` and `update` check the values against the schema (`ColumnCount`, `WrongValue`,
`NotNull`), the unique indexes against this transaction's tree (`Duplicate`, naming the
row that holds the key) and the row's length (`RowTooLong`), all before they change
anything: a refused call leaves the transaction as it was, and it can still commit.

A call that fails part way, after it began to edit (a block could not be read, say),
leaves the transaction refusing to commit (`Interrupted`). Drop it and start again.

### A view: `tables::View`

`table`, `tables`, `get`, `rows`, `large`, `index_from`, `index_range`, `index_len`,
`index_at` and `head`, as on a transaction.

### Definitions and values

| Item | What it is |
| --- | --- |
| `TableDef { name, columns, indexes }` | A table to create. Names of tables, columns and indexes are 1 to 255 bytes. |
| `Column::new(name, ty)` | A nullable column; `.not_null()`, and for TEXT `.collate(name)` (`"binary"` unless you say). |
| `Index::new(name, &columns)` | An index on one or more columns; `.unique()`, `.with_prefix()`, `.without_prefix()`. |
| `Index::primary(name, &columns)` | The table's primary key: unique, its columns not nullable. At most one a table. |
| `Type` | `Integer` (`i64`), `Real` (`f64`), `Text`, `Blob`, `Boolean`. |
| `Value` | `Null`, `Integer`, `Real`, `Boolean`, `Text`, `Blob`; `Value::text(..)`, `Value::blob(..)`. Two REALs are equal if their bits are: NaN equals NaN, `0.0` is not `-0.0`. |
| `Table` | A table's handle: `id`, `name`, `columns`, `indexes`, `column_id`. Cheap to clone. |

A `Table` is read from one version of the partition. A transaction checks, at its first
write to the table, that the table is in its tree as the handle has it: a table dropped
since is `NoTable`, and a handle whose id now names another table is `TableChanged`.
Reads through a stale handle find nothing.

## 4. Rows and values

- **A row's stored length is at most 1,024 bytes** (`tables::MAX_ROW`): the id, the
  version, a bit for each column's NULL, and the values. A TEXT or BLOB value over 255
  bytes (`tables::INLINE_MAX`) is stored in a record of its own, and if the row is
  still too long its longest strings are moved out too. A row that does not fit with
  every string moved out is refused `RowTooLong`. In practice that takes about a
  hundred large INTEGER columns.
- **A table has at most 4,032 columns**, and its smallest row must fit: NULL in each
  column that allows it, and the shortest value of its type in each NOT NULL column
  (an INTEGER or a BOOLEAN takes a byte, a REAL 8, an empty string 1). A definition
  that fails either is refused `BadDefinition`; at most 896 NOT NULL BOOLEAN columns,
  for example.
- **A large value is read whole** by `get` and `rows`, and in part through `large`, a
  `Record` that seeks and reads.
- **NULL and the empty string are different values.**
- **An INTEGER takes 1 to 10 bytes**, small magnitudes fewest; REAL takes 8 and BOOLEAN
  1.

## 5. Indexes

**The order of values**: NULL first; INTEGER and REAL as numbers (REAL by
`f64::total_cmp`); BOOLEAN false first; TEXT by the column's collation; BLOB as bytes.
Rows equal in every column of the index are in row id order.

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
an empty key is every row.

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
each merge a cache of probed rows (section 8).

`Collations::with_prefix(name, order, prefix)` adds one with a prefix function, whose
results must order as the strings do. A collation's order, and its prefix, must never
change once an index uses it: nothing can check it, and an index sorted one way and
searched another gives wrong answers. A handle or a server without a collation an index
uses refuses to use the index (`NoCollation`, or a conflict with no detail).

## 6. Row ids

An insert takes its id from the handle's cache. When the cache is empty, the insert
first **leases** a run of 256 ids, in a commit of its own that moves the head; the
transaction's own commit is then merged after it, which costs little when nobody else
wrote its tables (section 7).

- **Ids are unique and never used again, not dense**: ids left in a cache when the
  process stops, or taken by a transaction that was dropped, are skipped.
- **`db.reserve_ids(&table, n)`** leases ahead of time, for a transaction that should be
  accepted on the head.
- **A table created in a transaction** takes ids from its own counter until it is
  committed, with no lease.
- **`load_table`** fills a new table in one call, writing the records whole, sorted in
  memory: 4 to 8 seconds a table of a million rows on the second machine, where
  inserts one by one into an index without a prefix would take hours. It holds every
  row's stored entry and its index keys in memory until it is done.

## 7. Commits at the same time

A commit built on the head is accepted. Otherwise the merge replays what it did on the
head, table by table:

- **A table the head left alone is taken whole**, with no row read.
- **A table the head also wrote is merged row by row**: each row the commit wrote must
  still have the version it read (or still be absent, for an insert), and each unique
  key it wrote must be free on the head.
- **Creating and dropping tables** go through only if no other commit changed the
  catalog meanwhile, and a drop only if nobody wrote the table.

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

A rejection is `Error::Rejected` with `CommitRejection::Conflict(detail)`;
`tables::Rejection::of(&err)` reads it:

- `Rejection::Serialization { table, row }`: another commit wrote what this one relied
  on (the row; the table itself if `row` is 0; the catalog if `table` is 0). Running
  the transaction again on the new head can cure it.
- `Rejection::Constraint { table, index, row }`: a unique index holds the key this
  commit wrote for `row`, for another row. Running it again gives it again.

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
machine, with syncing on, one writer committed 71 changes a second; four and eight
writers on one table of 100,000 rows, almost every commit merged, about 45 between
them. A commit too large to merge within the worker's time limit (30 seconds) ends in
doubt instead of being added.

## 8. What a call costs

Measured on the second machine (an older laptop), with the default settings (a 16 MiB
block client cache, a 64 MiB tree memory budget) and syncing on, medians:

| Call | 10,000 rows | 100,000 | 1,000,000 |
| --- | --- | --- | --- |
| A row by id | 16 µs | 28 µs | 2.3 ms |
| An insert, no index | 15 µs | 70 µs | 133 µs |
| An index read, INTEGER with its prefix | 20 to 50 µs | 83 µs | 0.2 to 0.8 ms |
| An index read, TEXT with a prefix | 92 to 141 µs | 216 µs | 4.3 ms |
| An index read, TEXT without | 280 µs | 459 µs | 48 ms |
| An insert into an INTEGER index with its prefix | 19 µs | 122 µs | 0.5 ms |
| An insert into a TEXT index without a prefix | 237 µs | 410 µs | 50 ms |
| A commit of one insert | 8 ms | 13 ms | 14 ms |

At a million rows a table's records outgrow the block client's cache, and every row an
index search reads is a read from a block server: an index without a prefix costs tens
of milliseconds a call. The cache of probed rows (`with_probe_cache(true)`) saves the
reads that searches in one transaction or view repeat. With it, reads and inserts on the
indexes that read rows were 1.5 to 2 times faster at 10,000 and 100,000 rows, and the
run without it after it came back to the first; but the same measurement on an index
that reads no rows, where the cache can do nothing, once moved by as much, so take it as
likely, not shown. At a million rows the runs vary too much to say, and the cache
cannot help one insert a transaction.

## 9. What it does not do

- SQL, a planner, joins, expressions, aggregates or sorting beyond an index's order.
- Changing a schema: adding or removing a column, adding an index to a table that
  exists, renaming. Indexes are declared when the table is created.
- Foreign keys, CHECK constraints, defaults.
- Indexes in descending order, or on part of a value.
- Checked reads: two transactions can each read what the other writes and both be
  added (write skew), and a row inserted after a transaction began is not seen
  (a phantom). A transaction that must guard a row writes it.
- Merging changes to different columns of one row: the row is the unit of conflict.
- Streaming a large value in: it is written from bytes in memory.
- Reclaiming the space of dropped tables or old versions.

## 10. Rules to keep

1. Create the partition with `tables::KIND`, and pass `model::registry()` (or your
   registry with `tables::register_with`, and the same `Collations` on the handle).
2. Use `tables::worth_another_attempt` in a commit loop, so that a constraint violation
   is not run again.
3. After a rejection, read rows and ids again in the new transaction: keep nothing
   from the refused attempt but `Table` handles, which stay good.
4. Give an index on TEXT a prefix when its values differ in their first 8 bytes; never
   when they share them.
5. Change unique keys in an order that keeps them unique at each call.
6. Use `reserve_ids` before a transaction that must be accepted on the head, and
   `load_table` to fill a new table with many rows.
7. Never change a collation's order or prefix once an index uses it, and give the
   partition servers the same collations as the handles.
