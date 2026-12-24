# Client Guide: Tables

`magoidb::model::tables` is the library's second data model (partition type `"tables"`). It provides named tables of typed rows within a single partition, with schemas, indexes, unique keys, and row-level merging of concurrent commits.

This model serves as the storage foundation for a relational database. The SQL layer (`magoidb::sql`, see [`sql.md`](sql.md)) executes DDL statements, queries, and `INSERT`/`UPDATE`/`DELETE` operations on top of the API described here. The `tables` model itself does not include a query language, query planner, joins, or expression evaluation.

General concepts from [`introduction.md`](introduction.md)—systems, partitions, views, and commits in doubt—apply equally to `tables`. This document covers behavior specific to the table model.

- **API reference:** rustdoc in `src/model/tables.rs` and `src/model/tables/`
- **Design and benchmarks:** `docs/table-model-plan.md`

> **Verification note:** Every code snippet in this guide was compiled and run as written on a local system (on 21 November 2026; section 6 on 22 November; the `stoppable` example on 4 December). The concurrent-commit scenarios in sections 6 and 8 are verified by the test suite in `src/model/tables/tests/` on a simulated cluster. Three edge cases were not run directly: a row-ID lease ending in doubt, a merge exceeding its time limit, and loading 1,000,000 rows via individual inserts (the "hours" estimate in section 7 is extrapolated from the measured cost of a single insert).

---

## 1. The model

- **Tables:** Each table has a name, typed columns, and indexes. Columns and indexes can be added or dropped after creation (section 6), but a table cannot be renamed. A table lives inside a single partition; there are no cross-partition joins.
- **Rows:** Each row has a `u64` row ID starting at 1—unique within its table and never reused—and one value per live column. Every row operation addresses rows by this ID.
- **Row versions:** Every row stores a version number counting how many transactions have written it. During a merge, the partition server compares row versions to detect whether another commit modified a row since the transaction began. Applications never set row versions directly.
- **Indexes:** An index stores a table's row IDs ordered by the values of its indexed columns, breaking ties by row ID. A unique index rejects duplicate keys; any key containing `NULL` is treated as distinct from all other keys (including other keys containing `NULL`).
- **Storage layout:** All rows of a table are stored in a single record in row-ID order. Each index is stored in its own record. Any `TEXT` or `BLOB` value larger than 255 bytes is stored in a dedicated record of its own. These internal record keys are managed by the model and are not exposed to callers.
- **Handle-managed edits:** All mutations go through `tables::Tx`, which records a change log for merging. `tables::Tx` implements `Snapshot` for reading but does not implement `Edit`, so `magoidb::collections` and raw record edits cannot be mixed into a `tables` transaction.

---

## 2. Quick start

```rust
use magoidb::engine::{Error, LocalConfig, Engine, TreeCaps};
use magoidb::model::{self, tables};
use magoidb::model::tables::{Column, Index, TableDef, Type, Value};

let config = LocalConfig {
    registry: model::registry(),
    ..LocalConfig::default()
};
let engine = Engine::local("data", config)?;
engine.create_partition("shop", tables::KIND, TreeCaps::DEFAULT)?;
let db = tables::Db::new(&engine.partition("shop")?)?;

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

`model::registry()` registers the `tables` merge function with the library's built-in collations. Without it, the partition defaults to `HeadOnly`, and any commit whose base is behind the current head fails with `Stale`.

---

## 3. API reference

Every fallible call returns `engine::Error`. Model-specific errors are returned as a `tables::Error` wrapped inside `engine::Error::Model`; use `tables::Error::of(&err)` to extract them.

### Database handle: `tables::Db`

| Call | Description |
| --- | --- |
| `Db::new(&partition)` | Opens a handle using the library's built-in collations. Returns `WrongType` if the partition is not of type `"tables"`. |
| `partition()`, `collations()` | Returns the underlying partition handle or the handle's `Collations` set. |
| `Db::with_collations(&partition, collations)` | Opens a handle with a custom `Collations` set (section 5). |
| `with_probe_cache(on)` | Returns a handle whose transactions and views cache rows read during index searches (section 9). Off by default. |
| `begin()`, `view()`, `view_at(index)` | Starts a transaction at the current head, opens a read-only view at the current head, or opens a view at log entry `index`. `view_at` fails with `PartitionError::Reclaimed` for a version that has been dropped ([`introduction.md`](introduction.md), section 4). |
| `upload()` | Streams a `BLOB` to storage without an open transaction and without holding the payload in memory (section 4). |
| `reserve_ids(&table, n)` | Pre-leases `n` row IDs into the handle's cache (section 7). |

`Db` is cheap to clone; all clones share the same cache of leased row IDs.

### Errors: `tables::Error`

| Error | Cause |
| --- | --- |
| `WrongType` | `Db::new` was called on a partition whose type is not `"tables"`. |
| `TableExists`, `NoTable`, `TableChanged` | Table name already exists; no table exists with that name; or a `Table` handle is stale because its table's schema changed or its ID now refers to a different table. |
| `BadDefinition`, `DuplicateColumn`, `NoCollation`, `NoColumn`, `NoIndex` | Invalid table or index definition; duplicate column in a definition or in `update_rows`; or a referenced collation, column, or index does not exist. |
| `IndexExists` | An index with the given name already exists on some table in the partition (section 5). |
| `ColumnInUse { column, index }` | `drop_column` was called on a column referenced by `index`. |
| `BuildWithRows` | A transaction both built an index on a pre-existing table and modified rows of that table (section 6). |
| `ColumnCount`, `WrongValue`, `NotNull`, `RowTooLong` | Row values do not match the schema or exceed the maximum row size. `WrongValue` is also returned if an upload or BLOB reference is used in an index search key. |
| `ValueTooLong { len, limit }` | A read encountered a value longer than the transaction's `set_most_loaded` limit. |
| `TooLongToIndex { len }` | A value larger than 64 MiB (`MAX_INDEXED`) was written to an indexed column, or already existed in a column when building an index. |
| `NotStorable { column, why }` | An upload cannot be stored in `column` (for example, the column is indexed or the upload belongs to another partition), or a read reference was passed as a write value. |
| `NoReference` | `open_stored` was given a reference from another transaction/view, or a reference to a row modified since the reference was obtained. |
| `Duplicate { index, row }` | A unique index in the transaction's tree already holds the key for `row`. |
| `DuplicateRows { index, first, second }` | Two rows in a single batch would produce the same key in unique index `index`. Positions are 0-based: `second` is the first row that collides with an earlier row, and `first` is the earliest row with that key. |
| `NoRow`, `RowTwice`, `LastVersion` | Target row ID does not exist; a batch lists the same row ID twice; or a row has reached its maximum version (4 billion writes). |
| `LeaseInDoubt` | The final retry of a row-ID lease ended in doubt. |
| `Interrupted` | Any call (including `commit`) on a transaction that has already ended because an earlier call failed or was stopped mid-edit. |
| `Uncovered` | `commit` detected a modified key not covered by the transaction's change log (indicates a bug in the handle). |
| `Malformed`, `Stored` | A stored record cannot be decoded in the format expected by the model. |

### Transactions: `tables::Tx`

| Call | Description |
| --- | --- |
| `create_table(&def)` | Creates a table and returns its `Table` handle. Fails with `TableExists`, `IndexExists`, `BadDefinition`, `DuplicateColumn`, `NoCollation`, or `NoColumn`. |
| `load_table(&def, rows)` | Creates a table and bulk-loads `rows` with sequential IDs (1, 2, 3, …) in one call without per-row index searches (section 7). Validates definitions (including `IndexExists`) before reading any row, and validates each row as `insert` does; duplicate keys in a unique index fail with `Duplicate`, naming the first colliding row. |
| `drop_table(name)` | Drops the table along with all of its rows and records. Fails with `NoTable` if it does not exist. |
| `add_column(&table, &column, &fill)` | Adds a column and returns the updated `Table` handle. `fill` is returned for rows written before the column existed; pass `Value::Null` for no fill value (section 6). |
| `drop_column(&table, name)` | Drops a column and returns the updated `Table` handle. Fails with `ColumnInUse` if any index references the column. |
| `create_index(&table, &index)` | Builds an index over the table's rows and returns the updated `Table` handle. Fails with `IndexExists`, `Duplicate`, or `BuildWithRows` (section 6). |
| `drop_index(&table, name)` | Drops an index and returns the updated `Table` handle. Fails with `NoIndex` if it does not exist. |
| `table(name)`, `tables()` | Returns the `Table` handle for `name` if it exists; lists all table names in the partition. |
| `index_table(name)`, `index_names()` | Returns the `Table` handle owning index `name` if it exists; lists all index names in the partition in byte order. |
| `insert(&table, &values)` | Inserts a row with one value per live column and returns its assigned row ID. |
| `update(&table, row, &[(column, value)])` | Updates the specified columns of `row`. If a column appears more than once, the last value wins. Fails with `NoRow` or `NoColumn`. |
| `delete(&table, row)` | Deletes `row` and returns `true` if it existed, or `false` if it did not. |
| `insert_rows(&table, &rows)` | Inserts each `Vec<Value>` in `rows` and returns their assigned IDs in order. Validated atomically before any edits are applied. |
| `update_rows(&table, &columns, &rows)` | Updates `columns` for each `(row, values)` pair in `rows`. Validated atomically before any edits are applied. Fails with `NoColumn`, `DuplicateColumn`, `NoRow`, `RowTwice`, or `ColumnCount`. |
| `delete_rows(&table, &rows)` | Deletes all specified row IDs in one atomically validated call. Fails with `NoRow` for a missing row (unlike `delete`, which returns `false`) or `RowTwice`. |
| `get(&table, row)`, `rows(&table, from)` | Reads a single row by ID, or iterates over rows starting at ID `from` in ascending row-ID order. |
| `get_of(&table, &chosen, row)`, `rows_of(&table, &chosen, from)` | Same as `get` and `rows`, but returns only the columns in `chosen` (`Table::choose`) in the chosen order; out-of-line large values in unchosen columns are not read (section 4). |
| `large(&table, row, column)` | Opens a seekable `Record` on a large value for partial reads. Returns an empty `Record` if the value is not stored out-of-line. |
| `open_stored(&blob)` | Opens a `Record` on a large BLOB reference returned by `get_of` or `rows_of` (section 4). |
| `set_most_loaded(most)` | Configures reads to fail with `ValueTooLong` (based on stored length, without loading the payload) if a value exceeds `most` bytes. |
| `index_from(&table, index, &key)` | Iterates over row IDs in index order starting from the first row whose key is `>= key`. |
| `index_range(&table, index, from, to)` | Iterates over row IDs between two `Bound<&[Value]>` endpoints (section 5). |
| `index_range_rev(&table, index, from, to)` | Iterates over the same row IDs in reverse index order, reading backward in chunks of up to 4,096 bytes (each chunk ending where the previous chunk began). |
| `index_count(&table, index, from, to)` | Returns the number of row IDs `index_range` would yield for the same bounds (with the same error behavior) by performing only the endpoint searches without scanning intermediate slots (section 5). |
| `index_entries(&table, index, from, to)`, `index_entries_rev(..)` | Same row IDs as `index_range` / `index_range_rev`, paired with the first indexed column's value when the slot prefix holds the full value, without reading rows for the entries (section 5). |
| `index_len(&table, index)`, `index_at(&table, index, i)` | Returns the total number of entries in the index, or the row ID at 0-based position `i`. |
| `analyze(&table)` | Scans every row once, stores and returns the table's `Statistics` (row count and distinct-key counts per index prefix; section 5). Writes no rows or indexes. Fails with `NoTable` or `TableChanged` as reads do. |
| `analyze_all(&tables)` | Analyzes each table in order, completing all reads before writing any statistics records. |
| `statistics(&table)` | Returns the table's `Statistics` from the most recent analysis (including one performed in the current transaction), or `None` if never analyzed. |
| `stoppable(&flag, f)`, `stop_flag()` | Runs `f` with a `engine::StopFlag` that another thread can set to cancel execution; `stop_flag()` returns the active flag inside `f`. |
| `is_ended()` | Returns `true` if a previous call failed or was stopped mid-edit, causing all subsequent calls to fail with `Interrupted`. |
| `commit()` | Writes the change log and commits the transaction. A read-only transaction sends nothing to the server. `commit` is never stopped by a `StopFlag`. |
| `base()`, `db()` | Returns the log entry index the transaction started from, and its parent `Db` handle. |

#### Validation and error guarantees

- **Single-row writes:** `insert` and `update` validate schema constraints (`ColumnCount`, `WrongValue`, `NotNull`), unique indexes against the transaction's tree (`Duplicate`, naming the conflicting row), and row size (`RowTooLong`) before mutating any state. A rejected call leaves the transaction unchanged and still committable.
- **Batch writes:** `insert_rows`, `update_rows`, and `delete_rows` validate every row in the batch before applying any edit, so an error on any row leaves the transaction untouched. Unique keys are checked against the batch's net resulting state rather than row by row: a single `update_rows` call can shift keys (for example, incrementing every key by 1), swap keys in any order, or assign a key vacated by another row in the same batch. A collision with an existing row that keeps its key returns `Duplicate` (naming that row); a collision between two rows in the batch returns `DuplicateRows` (naming their 0-based positions). A batch writes the exact same records as equivalent single-row calls. An empty batch still validates the `Table` handle (and `update_rows` validates its column list) without making edits. The entire batch is held in memory until the call completes.
- **Mid-edit failures:** If a call fails after it has begun modifying the transaction's tree (for example, due to a block read failure), the transaction may be left in a partial state. Every subsequent call on that transaction—including reads and `commit`—fails with `Interrupted`, and `is_ended()` returns `true`. Drop the transaction and start a new one.

#### Stopping a running call

A call executed inside `stoppable` fails with `engine::Error::Tree(BTreeError::Stopped)` once another thread sets the `StopFlag`. If the call was stopped before it began mutating the tree, no changes are made, no row IDs are consumed, and the transaction can continue. If it was stopped mid-edit, the transaction ends just as it would after any other mid-edit failure (`is_ended()` becomes `true`). Row-ID leases (section 7) and `commit` are never stopped.

```rust
use magoidb::engine::{BTreeError, StopFlag, StopReason};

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

### Read-only views: `tables::View`

`View` exposes the same read methods as `Tx`: `table`, `tables`, `index_table`, `index_names`, `get`, `rows`, `get_of`, `rows_of`, `large`, `open_stored`, `index_from`, `index_range`, `index_range_rev`, `index_entries`, `index_entries_rev`, `index_count`, `index_len`, `index_at`, `statistics`, and `head`.

### Definitions and supporting types

| Type / Builder | Description |
| --- | --- |
| `TableDef { name, columns, indexes }` | Specification for a new table. Table, column, and index names must be 1 to 255 bytes. |
| `Column::new(name, ty)` | Defines a nullable column. Chain `.not_null()` to disallow `NULL`, and `.collate(name)` on `TEXT` columns (defaults to `"binary"`). |
| `Index::new(name, &columns)` | Defines an index over one or more columns. Chain `.unique()`, `.with_prefix()`, or `.without_prefix()`. |
| `Index::primary(name, &columns)` | Defines the table's primary key: unique, all columns `NOT NULL`, and marked as a constraint. At most one per table. |
| `Index::unique_key(name, &columns)` | Defines a unique key constraint: unique like `.unique()`, and marked as a constraint. |
| `Type` | Column types: `Integer` (`i64`), `Real` (`f64`), `Text`, `Blob`, `Boolean`. |
| `Value` | `Null`, `Integer`, `Real`, `Boolean`, `Text`, `Blob` (with helpers `Value::text(..)` and `Value::blob(..)`), and `Stored` for out-of-memory BLOBs—either an upload (`Value::upload(uploaded)`) or a read reference (section 4). Two `Real` values are equal if and only if their bit patterns match (`NaN == NaN`, `0.0 != -0.0`). |
| `Table` | Handle for a table at a specific schema version: `id`, `name`, `columns`, `indexes`, `index_by_id`, `column_id`, `search_reads(index, columns)` (section 5), `entry_value(index)` (section 5), and `choose(&columns)` for `get_of`/`rows_of` (section 4). Cheap to clone. |
| `Chosen` | A projection of live columns created via `Table::choose`: fails with `NoColumn` for unknown or dropped columns; a column listed twice is returned twice; an empty list checks only row existence. Passing a `Chosen` to a different table or schema fails with `TableChanged`. Call `.by_reference(&columns)` to return large values of those `BLOB` columns as `Value::Stored` references instead of loading them into memory. |
| `SearchReads` | Returned by `Table::search_reads`: `None`, `AmongOneValue`, or `Every` (section 5). |
| `Statistics` | Output of `analyze`: `rows()` returns the row count; `values(index)` returns distinct-value counts for the index's first column, first two columns, and so on (one count per column, or `None` if the index was not present during analysis). |

#### Handle validation

A `Table` handle reflects the table's schema from the partition version where it was fetched. Every read and write checks that the handle still matches the transaction's or view's tree: if the table has been dropped, the call fails with `NoTable`; if the table's schema changed or its ID now belongs to another table, the call fails with `TableChanged`. The first operation on a table reads its schema; subsequent operations compare against that cached schema.

---

## 4. Rows and values

- **Maximum row size (`tables::MAX_ROW`, 1,024 bytes):** A row's stored entry includes its row ID, version, column count at write time, a NULL bitmap (one bit per column), and the encoded column values. Any `TEXT` or `BLOB` value longer than 255 bytes (`tables::INLINE_MAX`) is stored in its own out-of-line record. If the row still exceeds 1,024 bytes, its longest remaining `TEXT` and `BLOB` values are moved out-of-line as well. If the row still does not fit with all `TEXT` and `BLOB` values moved out, the write fails with `RowTooLong` (in practice, this requires roughly a hundred large `INTEGER` columns).
- **Column limits:** A table can have at most **4,024 columns** over its entire lifetime, including dropped columns. In addition, the table's smallest possible row must fit within `MAX_ROW`—that is, `NULL` for every nullable column and the shortest possible value for every `NOT NULL` column (1 byte for `INTEGER` or `BOOLEAN`, 8 bytes for `REAL`, 1 byte for an empty `TEXT`/`BLOB`). A definition that violates either rule fails with `BadDefinition` (for example, a table can have at most 895 `NOT NULL` `BOOLEAN` columns).
- **Scalar encoding sizes:** `INTEGER` takes 1 to 10 bytes (smaller magnitudes use fewer bytes), `REAL` takes 8 bytes, and `BOOLEAN` takes 1 byte.
- **`NULL` vs. empty string:** `NULL` and `""` are distinct values.
- **Reading large values:** `get` and `rows` load large values into memory in full. To read a slice of a large value without loading all of it, call `large(&table, row, column)` to obtain a seekable `Record`.
- **Streaming values larger than memory:** `db.upload()` writes a `BLOB` incrementally without an open transaction and without buffering the full payload in memory. Wrap the finished upload with `Value::upload` to store it in any number of rows across any transactions on the same partition (including retries after a conflict); each row points to the stored blocks directly without copying bytes. To read the value back without loading it into memory, use `Chosen::by_reference` with `get_of` or `rows_of` to obtain a `Value::Stored` reference, then call `open_stored` for a `Record` handle (valid until the transaction modifies that row or ends):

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

  Uploaded values cannot be stored in an indexed column because index operations read indexed values in full. An upload that is never stored in any row is invisible to all transactions, and its blocks are reclaimed once they age past 24 hours.

  An upload remains usable for at least 24 hours after it starts (`ReclaimConfig::unfinished_for`). After that window, any write referencing it fails with `engine::Error::UploadExpired` without modifying the transaction, so the transaction remains usable; upload the bytes again. If the upload expires between the write and `commit`, the commit is rejected with `Expired`.
- **Projected reads (`get_of` and `rows_of`):** Read only the columns specified in a `Chosen` handle, in the specified order. The row's main entry is still read in full, but unchosen columns are skipped without constructing `Value` instances, and out-of-line records for unchosen large values are not read:

  ```rust
  let names = users.choose(&["name", "id"])?;
  assert_eq!(
      view.get_of(&users, &names, ann)?,
      Some(vec![Value::text("Anne"), Value::Integer(7)])
  );
  ```

  Columns added after a row was written return their fill value, just like `get`. Because a `Chosen` is bound to the schema it was created from, call `choose` again on the new `Table` handle after any schema change.

---

## 5. Indexes

### Value ordering

Index keys sort by column in the following order:

- `NULL` sorts before all non-null values.
- `INTEGER` and `REAL` sort numerically (`REAL` uses `f64::total_cmp`).
- `BOOLEAN` sorts `false` before `true`.
- `TEXT` sorts according to the column's collation.
- `BLOB` sorts lexicographically by byte value.

Rows that are equal across all indexed columns are ordered by ascending row ID.

`Collations::compare(collation, a, b)` implements this ordering for two values of the same type (using the named collation for `TEXT`, or byte order if `collation` is `None`). It returns `None` if the two values have different types, if the collation is unknown, or if either value is an upload or reference. `magoidb::sql` uses `Collations::compare` so that SQL comparisons match index ordering ([`sql.md`](sql.md), section 5.3).

### Slot formats (prefixed vs. unprefixed)

Every index slot stores a row ID. In a prefixed index, each slot also stores an 8-byte prefix of the first indexed column's value immediately before the row ID:

| First column type | Default slot format and behavior |
| --- | --- |
| `INTEGER`, `REAL`, `BOOLEAN` | **Prefixed** by default (disable with `.without_prefix()`). The 8-byte prefix encodes the entire value, so single-column comparisons need no row reads—the cheapest index form. |
| `TEXT` | **Unprefixed** by default (enable with `.with_prefix()`). Uses the collation's prefix function (first 8 bytes for `"binary"`, first 8 ASCII-lowercased bytes for `"nocase"`). |
| `BLOB` | **Unprefixed** by default (enable with `.with_prefix()`). Stores the first 8 bytes. |

Without a prefix, every binary-search step reads a row from the table—about 20 row reads per lookup on a 1,000,000-row table. Enable `.with_prefix()` on `TEXT` columns whose values diverge within the first 8 bytes; omit it when values share a common 8-byte prefix (such as `U0000000001` and `U0000000002`), where a prefix provides no benefit.

### Range reads

A search key provides values for a leading prefix of the index's columns (one or more columns):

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

- **Start bound:** `Included(k)` begins at the first row matching `k`; `Excluded(k)` begins after the last row matching `k`.
- **End bound:** `Included(k)` ends after the last row matching `k`; `Excluded(k)` ends before the first row matching `k`.
- **`index_from(t, i, &k)`** is shorthand for `Included(k)` to `Unbounded`. An empty key matches every row in the index.
- **`index_range_rev`** accepts the same bounds with the same semantics and yields row IDs in reverse order (with ties ordered by descending row ID). Reading the last rows of a range fetches only a single 4,096-byte chunk, whereas `index_range` would scan every preceding slot.

### Range counts

`index_count(t, i, from, to)` accepts the same bounds as `index_range` and returns the number of matching row IDs without scanning intermediate slots. It performs at most two binary searches (one per bounded endpoint; none for `Unbounded`) and subtracts their positions. Crossing bounds return `0`.

During each endpoint search, the index reads a slot's row only when the slot prefix cannot decide the comparison: never for a single-column prefixed `INTEGER`, `REAL`, or `BOOLEAN` index with a non-`NULL` key, and otherwise only for the rows probed in the final steps (for example, `TEXT` strings that match in their first 8 bytes, multi-column keys, or `NULL`). When the probed-row cache is enabled, a subsequent `index_range` over the same bounds reuses those cached rows. `index_count` is a read-only operation and records nothing in the transaction's commit log.

### An entry's first value

`index_entries(t, i, from, to)` and `index_entries_rev(t, i, from, to)` return the same row IDs as `index_range` and `index_range_rev`, paired with `Option<Value>` for the index's first column whenever the slot prefix encodes the full value—reading no rows for the yielded entries (endpoint searches still read rows as in `index_count`).

This is available on prefixed indexes whose first column is `INTEGER`, `REAL`, or `BOOLEAN` (`table.entry_value(index)` returns `true` for these indexes). Because `NULL`, the minimum `INTEGER` (`i64::MIN`), and one `REAL` NaN all share the all-zeros prefix, `INTEGER` and `REAL` entries with an all-zeros prefix return `None` so callers can read the row to distinguish them; on `BOOLEAN`, all zeros is always `NULL`. All other indexes return `None` for every entry.

```rust
// The users whose `id` is 5 or more, each row id with its `id`, no row read for one.
let ids: Vec<(u64, Option<Value>)> = view
    .index_entries(&users, "pk", Bound::Included(&[Value::Integer(5)]), Bound::Unbounded)?
    .collect::<Result<_, _>>()?;
assert_eq!(ids, [(ann, Some(Value::Integer(7)))]);
```

### Estimating row reads during searches

`table.search_reads(index, columns)` reports, from the index's definition, which rows a search using a key of the first `columns` columns will read:

- **`SearchReads::None`:** Empty key, or a 1-column key on a prefixed `INTEGER`, `REAL`, or `BOOLEAN` index (the prefix settles every comparison). *Caveat:* a key whose first value is `NULL` or `i64::MIN` (all-zeros prefix) still reads rows despite this return value.
- **`SearchReads::AmongOneValue`:** Prefixed index with a multi-column key, or with a `TEXT` or `BLOB` first column (reads a row at each search step among slots sharing the target prefix—roughly the rows sharing one value of the first column).
- **`SearchReads::Every`:** Unprefixed index (reads a row at every search step, roughly `log2` of the index length).
- **`None` (outer `Option`):** The table has no index with that name.

The SQL planner uses `search_reads` to cost index lookups ([`sql.md`](sql.md), section 4).

### Statistics

`analyze(&table)` scans every row of the table once (as visible to the transaction) and stores a statistics record for the table containing:

- the total row count, and
- for each index the handle can open, the number of distinct values of its first column, its first two columns combined, and so on.

Two keys count as the same value if they compare equal under the index's ordering (`TEXT` by column collation, and `NULL` equal to `NULL`). Each count is greater than or equal to the preceding column's count and at most the row count; all counts are `0` for an empty table. Indexes whose collation is missing from the handle are skipped.

During `analyze`, every row's values for all indexed columns (including large values) are held in memory.

**Statistics age over time:** Inserts, updates, deletes, and schema changes do not update statistics. An index created after the last analysis has no statistics until `analyze` is run again, and entries for dropped indexes are ignored when read. `drop_table` removes the statistics record along with the table. `magoidb::sql`'s `ANALYZE` runs this call and its planner reads the stored statistics ([`sql.md`](sql.md)). Commits log an entry for the statistics record, and merges never reject a commit over statistics (section 8).

### Index naming, constraints, and unique keys

- **Partition-wide unique names:** Index names must be unique across the entire partition, not just within a single table. `create_table`, `load_table`, and `create_index` reject duplicate names with `IndexExists` before making any edits. Use `index_table(name)` to find the table owning an index and `index_names()` to list all index names. Names are matched byte-for-byte.
- **Constraint marker:** `Index::is_constraint()` returns `true` for `Index::primary` and `Index::unique_key`, and `false` for indexes made unique with `.unique()`. The `tables` model itself does not enforce any special behavior for this flag (`drop_index` drops constraint-marked indexes like any other), but `magoidb::sql` refuses `DROP INDEX` on marked indexes ([`sql.md`](sql.md)).
- **Unique keys:** Uniqueness is checked on each write call against the transaction's tree, and re-checked during merge against the head. When using single-row `update` calls, order edits so uniqueness holds after every call (for example, to swap two rows' keys, move one row to a free key first; or use `update_rows`, which validates uniqueness against the batch's final state).

### Collations

Collations are looked up by name in the handle's `Collations` set. Partition servers must be configured with the exact same `Collations` set, because merges use collations to maintain index order:

```rust
use magoidb::model::tables::Collations;

let collations = Collations::new().with("reverse", |a: &str, b: &str| b.cmp(a));
let mut config = LocalConfig::default();
tables::register_with(&mut config.registry, collations.clone());
// ... Engine::local(dir, config), then:
let db = tables::Db::with_collations(&partition, collations)?;
```

`tables::register_with` registers the `tables::Tables` merge function with the given collations. For additional server-side configuration, construct and register `Tables` directly—for example, `Tables::new(collations).with_probe_cache(true).register(&mut config.registry)` enables a probed-row cache during merges (section 9).

- **Custom prefix functions:** `Collations::with_prefix(name, order, prefix)` registers a collation with a prefix function whose byte order must be consistent with `order`. **Never change a collation's ordering or prefix function once an index uses it:** this cannot be detected automatically, and searching an index sorted under a different order yields wrong results. If a handle or server lacks a collation required by an index, operations on that index fail (`NoCollation` on the client, or a conflict with no detail during merge).
- **Direct string comparison:** `Collations::compare_text(name, a, b)` compares two `&str` values under the named collation without wrapping them in `Value`, returning `None` if the collation is not registered.
- **Stem end functions (for `LIKE`):** An optional end function allows `magoidb::sql` to convert a `LIKE` pattern's literal prefix (*stem*, the characters before the first wildcard) into a single index range scan ([`sql.md`](sql.md), section 4):
  - `.with_stem_end(name, f)` attaches an end function to a collation already registered under `name` (panics if `name` is not in the set).
  - `stem_end(name, stem)` returns `Some(Some(end))`, `Some(None)` if the stem has no upper bound, or `None` if `name` is unknown or has no end function.
  - **Contract (unchecked; the collation author's responsibility):** A string *begins with* a stem if its leading characters each compare equal to the corresponding stem character as single-character strings under the collation. Every string that begins with `stem` must sort `>= stem` and `< f(stem)` (when `f(stem)` returns `Some`), with `None` meaning no string sorts above all matching strings. The range may include extra non-matching strings, but must never omit a matching string.
  - **Built-in end functions:** `"binary"` increments the stem's last character to the next Unicode scalar value (skipping surrogate code points) and drops trailing `U+10FFFF` characters to increment the preceding character. `"nocase"` applies the same rule to the ASCII-lowercased stem, which can include a few extra strings (for example, the range for `@` includes strings starting with `[` through `` ` ``).
  - Collations added with `with` or `with_prefix` have no end function by default, so `LIKE` queries on those columns fall back to row filtering.

---

## 6. Schema changes

Four methods on `Tx` alter an existing table's schema. Each returns the table's new `Table` handle; the previous handle becomes invalid immediately and any further use fails with `TableChanged`:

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

In SQL, `ALTER TABLE ... ADD [COLUMN]` invokes `add_column` (using `DEFAULT` as the fill value), and `ALTER TABLE ... DROP [COLUMN]` invokes `drop_column` ([`sql.md`](sql.md), section 4).

### Rules and behavior

- **No rows are rewritten on `add_column`:** Every stored row records how many columns existed when it was written. When a column added later is read from an older row, it returns the column's **fill value**—the value passed to `add_column`, stored immutably in the schema. Passing `Value::Null` specifies no fill value (older rows read as `NULL`); `NOT NULL` columns require a non-null fill value. A fill value is not a default value: `insert` still requires an explicit value for every column. `TEXT` and `BLOB` fill values are limited to 255 bytes. Rewriting a row persists the fill value directly into that row.
- **Dropped columns keep their slots:** A dropped column's slot is never reclaimed and continues to count toward the 4,024-column limit (section 4). Its name may be reused for a new column. Its existing values—and any out-of-line large-value records—remain on disk until each row is next updated or deleted; `drop_column` neither rewrites rows nor frees space.
- **Drop constraints:** A column referenced by an index cannot be dropped (`ColumnInUse`); drop the index first. The table's last remaining live column cannot be dropped.
- **Client-side index builds:** `create_index` scans every row in the transaction's tree and sorts the keys in memory; a duplicate key in a unique index fails with `Duplicate`. At commit time, the merge adopts the built index wholesale if no other commit modified the table meanwhile; otherwise it brings the index up to date with rows modified since the transaction's base (*catch-up*).
- **No mixing index builds with row writes:** A transaction that builds an index on a pre-existing table cannot write rows to that table either before or after `create_index`; the second call fails with `BuildWithRows`. Perform row writes in a separate transaction. A table created in the same transaction permits both row writes and index builds.
- **Schema-change serialization:** Every schema change (`create_table`, `load_table`, `drop_table`, or any of the four alter calls) conflicts with any other schema change committed on any table since the transaction began, resulting in a catalog serialization failure (`Rejection::Serialization { table: 0, .. }`)—or, for a `drop_table` of a table that was concurrently altered or dropped, a serialization failure on that table (`row: 0`). Retry the transaction.
- **Row writes vs. schema changes:** A transaction that modifies rows of a table whose schema changed since it began fails with a serialization failure on that table (`row: 0`). When retrying, re-fetch the `Table` handle inside the new transaction; reusing the old handle fails immediately with `TableChanged` (which is not a commit rejection and should not be retried with the same handle).

### Catch-up limits

When catching up a newly built index, the merge reads the commit logs of all entries committed since the build transaction's base to find modified rows and updates only those entries (costing 2 row reads and up to 2 index searches per changed row).

A build fails with a table serialization failure (committing nothing) if any of the following limits is exceeded:

- **Intervening commits:** More than 4,096 entries were committed since the base (controlled by the partition server's `max_between`).
- **Changed rows:** More than 512 changed rows for a prefixed index (`tables::CATCH_UP_ROWS`) or 32 for an unprefixed index (`tables::CATCH_UP_ROWS_PLAIN`). This budget is shared across all indexes built in a single transaction (on one or multiple tables): each changed row consumes `1/512` of the budget for a prefixed index and `1/32` for an unprefixed index.
- **Log bytes read:** Intervening commit logs exceed 16 MiB total (`tables::CATCH_UP_LOG_BYTES`) across all tables. A large concurrent commit on an unrelated table can therefore cause a build to fail.
- **Oversized indexed value:** A concurrent commit wrote a value larger than 64 MiB into an indexed column (retrying the build then fails with `TooLongToIndex`).

There is currently no fallback for a build that repeatedly fails catch-up on a busy table: build the index when write traffic is quiet, or use a prefixed index. Each retry rebuilds the index from scratch, and any base older than one hour fails with `BaseTooOld` regardless of catch-up.

### Concurrent schema-change outcomes

Both transactions start from the same head; **A** commits first, then **B**:

| Transaction A | Transaction B | Result for B's commit |
| --- | --- | --- |
| Adds a column to `t` | Inserts into `t` | Serialization failure on table `t`; retry after re-fetching `t` |
| Inserts into `t` | Adds a column to `t` | Merged; A's row reads the fill value |
| Inserts into `t` | Drops a column or index of `t` | Merged |
| Inserts into `u` | Builds an index on `t` | Merged; the index is adopted wholesale |
| Inserts, updates, or deletes rows of `t` | Builds an index on `t` | Merged; the index is caught up |
| Inserts a row with a key another row already has | Builds a unique index on that key | Constraint violation (names the index and A's row) |
| Writes more rows of `t` than the catch-up limit | Builds an index on `t` | Serialization failure on table `t` |
| Builds an index on `t` | Inserts into `t` | Serialization failure on table `t` |
| Creates `x`, drops a table, or alters any table | Alters `t`, or creates or drops a table | Serialization failure on the catalog (or on table `t` if B drops `t` after A altered or dropped `t`) |
| Builds index `i` on `t` | Builds index `i` on `u` | Serialization failure on the catalog; retrying fails with `IndexExists` |
| Alters `t` | Leases row IDs for `t` | Merged |

---

## 7. Row IDs

`insert` allocates row IDs from the `Db` handle's cache. When the cache is empty, `insert` first **leases** a block of 256 IDs (`LEASE_IDS`) in a separate commit that advances the partition head. The caller's transaction is then merged onto the new head, which is inexpensive when no other writer modified its tables (section 8).

- **Unique, never reused, not dense:** Row IDs left unused in a cache when a process exits, or allocated by a transaction that is dropped without committing, are permanently skipped.
- **Pre-leasing (`db.reserve_ids(&table, n)`):** Leases IDs in advance so a subsequent transaction can commit directly on the head without triggering a merge.
- **Newly created tables:** A table created within a transaction allocates row IDs from its own counter until committed, requiring no lease.
- **Batch allocation (`insert_rows`):** Allocates all IDs after validating the batch. If the cache runs out partway through, a single lease of `max(256, remaining_needed)` refills it—so a batch performs at most one lease commit unless another caller sharing the handle's cache consumes IDs concurrently. A rejected batch consumes no IDs; if a lease fails (for example, with `LeaseInDoubt`), any IDs already taken from the cache are returned to it.
- **Bulk loading (`load_table`):** Populates a new table in a single call, sorting and writing records in memory without per-row index searches. On the benchmark laptop, loading 1,000,000 rows takes 4 to 8 seconds, compared to hours for one-by-one inserts into an unprefixed index. `load_table` holds every row's encoded entry and all index keys in memory until it finishes.

---

## 8. Concurrent commits

A commit built on the current head is accepted directly. Otherwise, the merge function replays its changes onto the head, table by table:

- **Tables untouched on the head** are adopted wholesale without reading individual rows.
- **Tables modified on the head** are merged row by row: every row written by the commit must still have the version the transaction read (or still not exist, for an insert), and every written unique key must still be free on the head.
- **Catalog changes:** `create_table` and `drop_table` succeed only if no other commit modified the catalog or any schema meanwhile; `drop_table` also requires that no other commit modified the dropped table. Schema-change rules are detailed in section 6.

### Concurrent commit outcomes

Both transactions start from the same head; **A** commits first, then **B**:

| Transaction A | Transaction B | Result for B's commit |
| --- | --- | --- |
| Inserts into `t` | Inserts into `t` | Merged |
| Inserts into `t` | Inserts into `u` | Merged (wholesale) |
| Updates row 1 | Updates row 2 | Merged |
| Updates row 1 | Updates row 1 (different column) | Serialization failure, row 1 |
| Updates row 1, then reverts it in a later commit | Updates row 1 | Serialization failure, row 1 |
| Deletes row 1 | Updates row 1 | Serialization failure, row 1 |
| Inserts unique key `k` | Inserts unique key `k` | Constraint violation |
| Deletes the row with key `k` | Inserts a row with key `k` | Rejected at B's `insert` (B's tree still sees A's row) |
| Updates row 1 | Reads row 1, updates row 2 | Merged (reads are not checked) |
| Creates table `x` | Creates table `y` | Serialization failure; succeeds on retry |
| Creates table `x` | Inserts into `t` | Merged |
| Drops `t` | Inserts into `t` | Serialization failure |
| Inserts into `t` | Analyzes `t` | Merged; B's statistics (from the rows B saw) are kept |
| Analyzes `t` | Analyzes `t` | Merged; A's statistics are kept and B's statistics entry is dropped |
| Drops `t` | Analyzes `t` | Merged; B's statistics entry is discarded |

Merges never reject a commit over statistics: because statistics are approximations, B's statistics are kept whenever the head left that table's statistics record unchanged from B's base (including when a table is created and analyzed in the same transaction).

### Rejections and retry loops

A commit rejection is returned as `Error::Rejected` containing `CommitRejection::Conflict(detail)`. Decode it with `tables::Rejection::of(&err)` (or `Rejection::decode(&detail)`):

- **`Rejection::Serialization { table, row }`:** Another commit modified state that this transaction relied on—the specific row, the table itself if `row == 0`, or the catalog if `table == 0`. Retrying the transaction on the new head can resolve it.
- **`Rejection::Constraint { table, index, row }`:** A unique index on the head already holds the key written for `row` on another row. Retrying will fail again. Use `Table::index_by_id(index)` to retrieve the index's definition and name.

Use **`tables::worth_another_attempt(&reason)`**—not `model::worth_another_attempt`—to decide whether to retry in a commit loop. It returns `true` for serialization failures, `BaseTooOld`, `Expired`, and `Stale`, and `false` for constraint violations:

```rust
use magoidb::engine::Head;
use magoidb::model::Backoff;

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

### Commits in doubt and merge throughput

- **Commits in doubt:** Always resume an `InDoubt` commit via `partition().resume(pending)`; never re-run it ([`transactions.md`](transactions.md)).
- **Leases in doubt:** If a row-ID lease ends in doubt, the handle automatically issues a new lease (wasting at most one block of IDs). If the final lease attempt still ends in doubt, the insert fails with `tables::Error::LeaseInDoubt`; nothing from the caller's transaction was sent, so the transaction can be retried safely.
- **Merge throughput and timeout:** Merges run serially on the partition's single worker thread, one commit at a time. On the benchmark laptop with fsync enabled, a single writer committed 74 to 105 changes/second, and 4 to 8 concurrent writers on a single 100,000-row table (with nearly every commit merging) achieved 72 to 78 commits/second combined. A commit too large to merge within the worker's 30-second time limit ends in doubt rather than being committed.

---

## 9. Performance and costs

All measurements below were taken on an older laptop ("the second machine") with default settings (16 MiB block client cache, 64 MiB tree memory budget) and fsync enabled. Values are medians; ranges show the spread across four runs whenever they differed by more than 10%. The core operations, index builds, writers and row-scan equivalents were measured on 23 December 2026, after a table's rows were split into chunks (index builds and writers in one run each); the `analyze` and in-memory figures are older.

### Core operations

| Operation | 10,000 rows | 100,000 rows | 1,000,000 rows |
| --- | --- | --- | --- |
| Row lookup by ID | 4–7 µs | 6–8 µs | 0.15–0.18 ms |
| Insert (no index) | 5–17 µs | 14–18 µs | 5–19 µs |
| Index read (`INTEGER`, prefixed) | 13–58 µs | 37–100 µs | 0.18–0.89 ms |
| Index read (`TEXT`, prefixed) | 19–82 µs | 34–151 µs | 0.7–2.2 ms |
| Index read (`TEXT`, unprefixed) | 51–182 µs | 0.20 ms | 3–12 ms |
| Insert into `INTEGER` index (prefixed) | 8–35 µs | 13–59 µs | 0.14–0.40 ms |
| Insert into `TEXT` index (unprefixed) | 45–118 µs | 71–141 µs | 10–13 ms |
| Commit of one insert (no index) | 6–7 ms | 6–8 ms | 6–8 ms |
| Commit of one insert (`INTEGER` index, prefixed) | 6–8 ms | 8–9 ms | 9–18 ms |
| Commit of one insert (`TEXT` index, unprefixed) | 4–8 ms | 8–10 ms | 14–24 ms |

The fastest operations varied by up to 5× from run to run on this machine. Treat these figures as order-of-magnitude guides.

Batch calls perform the same per-row searches and edits as single-row calls, plus an in-memory sort per unique index to check for intra-batch duplicates; they were not benchmarked separately.

### Probed-row cache

At 1,000,000 rows, a table's records exceed the 16 MiB block client cache, so every row read during an index search requires a round-trip to a block server—making unprefixed index operations take around ten milliseconds.

Enabling `with_probe_cache(true)` caches rows read by index searches within a transaction or view to avoid repeated reads. At 10,000 and 100,000 rows, reads and inserts on indexes that read rows at every search step were mostly 1.2–5× faster with the cache enabled. However, an index that reads no rows—where the cache has no effect—once showed a similar run-to-run swing, so treat this speedup as likely rather than proven. At 1,000,000 rows, run-to-run variance was too high to draw a conclusion, and the cache cannot help transactions that perform only a single insert.

### Schema changes and index builds

`add_column`, `drop_column`, and `drop_index` modify only schema metadata and do not touch rows, regardless of table size. `drop_table` removes the table's rows chunk by chunk: 82 ms at 1,000,000 rows and 275 ms at 3,000,000, before the commit.

Building an index on a prefixed `INTEGER` column vs. an unprefixed `TEXT` column on the same machine:

| Rows | `create_index` call | Commit (solo) | Commit beside a concurrent writer |
| --- | --- | --- | --- |
| 10,000 | 15 / 21 ms | 11 / 8 ms | 59 ms (500 changed rows) / 43 ms (30 rows) |
| 100,000 | 151 / 348 ms | 45 / 26 ms | 524 ms / 186 ms |
| 1,000,000 | 1.8 / 2.5 s | 540 / 159 ms | 1.8 s / 1.0 s |

When committing beside a concurrent writer, catch-up runs on the partition's single worker thread, blocking other commits while it executes. At 1,000,000 rows, catch-up costs roughly 2.6 ms per changed row for a prefixed index and 27 ms per changed row for an unprefixed index. The catch-up limits in section 6 keep this pause to a few seconds.

### Statistics (`analyze`)

On the same machine, analyzing a table with five `INTEGER` indexes took 113–160 ms at 100,000 rows and 2.0–2.1 s at 1,000,000 rows (roughly 3× the cost of a full table scan per row). Its commit took ~5 ms regardless of table size (writing a single record).

In-memory usage during `analyze` is roughly 190 bytes per row for five `INTEGER` columns (183 MiB at 1,000,000 rows, plus the payload bytes of any indexed `TEXT` or `BLOB` values). Although process RSS did not visibly grow in the benchmark (likely reusing heap memory freed after bulk loading), budget that memory explicitly.

### Operation costs relative to a full table scan

Measured on the same machine on cold transactions (`docs/chunked-rows-plan.md`, step 5), expressed in **row-scan equivalents** (where scanning one row takes 0.42–0.72 µs):

- **Spread row lookups in ascending ID order:** 9–10 (100k rows), 10–12 (300k), 8–208 (1M), 9–203 (3M). From 1M rows the cost increases as IDs grow sparser (about 12 for 1 row in 16, 24–34 for 1 in 64); spread lookups break even with a full table scan at roughly 1 in 9 to 1 in 12 rows.
- **Random row lookups by ID:** 6–8 (1k rows), 12 (100k), 126–159 (1M), 185–228 (3M); from 1M the table exceeds the 16 MiB block client cache.
- **Prefixed `INTEGER` index search:** 14–16 (1k rows), 68–82 (100k), 132–143 (1M). `index_count` costs 0.4–0.8× a search.
- **Unprefixed `TEXT` index search:** 103 (1k rows), 380–420 (100k), 3,600–3,900 (1M)—one row read at each of its `ceil(log2 n)` steps. `index_count` costs roughly one search.
- **In-memory row operations:** Holding a row in memory costs 0.18–0.31; testing one held row against another costs 0.19–0.29.

---

## 10. Limitations

The `tables` model does not support:

- **Joins, aggregates, or arbitrary sorting** directly in its own API. Use `magoidb::sql` ([`sql.md`](sql.md)) for DDL, single-table writes, expressions, multi-table joins (with indexed lookups or materialized inputs), aggregates, `GROUP BY`, `HAVING`, `DISTINCT`, `ORDER BY`, `LIMIT`, cost-based index selection, multi-index reads, and column projection.
- **Renaming** tables, columns, or indexes; **changing** a column's type or collation; or **dropping** a column together with its indexes in a single call.
- **Reclaiming space from dropped columns:** Dropped column values stay stored until each row is rewritten or deleted and all historical versions referencing them have been dropped.
- **Foreign keys, `CHECK` constraints, or default values** (a column's fill value is not a default).
- **Descending indexes** or **partial-value (prefix-only) indexes**.
- **Read-set conflict detection (serializable isolation):** Two concurrent transactions can each read what the other modifies and both commit (write skew), and rows inserted after a transaction starts are not visible to it (phantoms). To guard a row against concurrent modification, the transaction must write to it.
- **Column-level merging:** Conflict detection operates at the row level; concurrent updates to different columns of the same row conflict.
- **Streaming `TEXT` uploads:** `db.upload()` supports `BLOB` values only.
- **Space reclamation** for dropped tables or historical versions.

---

## 11. Rules to follow

1. **Register the model and collations:** Create the partition with `tables::KIND` and configure the system with `model::registry()` (or register custom collations with `tables::register_with` and pass the exact same `Collations` set to `Db::with_collations`).
2. **Use `tables::worth_another_attempt` in retry loops** so constraint violations are not retried.
3. **Re-fetch rows, IDs, and `Table` handles on retry:** After a commit rejection, re-read all data and fetch each `Table` handle inside the new transaction; a concurrent schema change invalidates old handles (`TableChanged`).
4. **Choose `TEXT` index prefixes carefully:** Enable `.with_prefix()` when values diverge within their first 8 bytes; omit it when values share an 8-byte prefix.
5. **Preserve uniqueness at each single-row call:** When updating unique keys with individual `update` calls, order edits so uniqueness holds after every step (or use `update_rows`).
6. **Pre-lease IDs and bulk-load when appropriate:** Call `reserve_ids` before transactions that need to commit directly on the head, and use `load_table` to populate new tables with large datasets.
7. **Keep collations immutable and consistent:** Never change a collation's ordering or prefix function once an index uses it, and ensure partition servers and client handles use the exact same `Collations` set.
8. **Isolate index builds:** Build indexes in transactions that do not modify rows of the target table, preferably during quiet periods, and use prefixes where section 5 recommends them—otherwise catch-up against heavy write traffic can fail repeatedly.
9. **Drop indexes before columns:** Drop all indexes referencing a column before calling `drop_column`, and remember that dropped column bytes remain stored until rows are rewritten or deleted.
