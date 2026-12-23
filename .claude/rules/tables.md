---
paths:
  - "src/model/tables.rs"
  - "src/model/tables/**"
  - "src/bin/load/tables.rs"
  - "src/bin/load/writers.rs"
  - "docs/table-model-plan.md"
  - "docs/schema-change-plan.md"
  - "docs/sql-new-reads-plan.md"
  - "docs/sql-stop-plan.md"
  - "docs/sql-server-plan.md"
  - "docs/client/tables.md"
---

# The table model (`src/model/tables.rs`, `docs/table-model-plan.md`)

The table model stores tables of typed rows in one partition. A table has a schema, indexes and unique keys. It is the partition type `"tables"` (`tables::KIND`), and `magoidb::sql` is built on it.

The model is built on the model library, `collections` and `engine`. `model::registry()` registers it with the library's two collations.

The file comments and rustdoc describe the formats, the calls and the steps of the merge. This file keeps the rules that several files share, the decisions and the traps. `docs/client/tables.md` describes the model for its users.

## Terms

- The *handle* is what a client uses: `Db`, and its `Tx` and `View`.
- The *base* is the committed entry that a transaction started from. The *head* is the last committed entry. A commit is *on the head* if its base is still the head. Otherwise it is *off the head*, and the merge function must merge it.
- The *proposal* is the tree that a commit asks to have added. The *merged tree* is what the merge function builds from the head and the proposal.
- The *entries between* are the committed entries after the base, up to the head.
- The *log* is a record in which each commit lists what it did. The merge function replays it. The *stamp* is a record that holds the index of the commit's base.
- The *catalog* is the record of the tables' names and ids.
- A *slot* is a column's place in the stored rows. A dropped column keeps its slot. A *live* column is one that is not dropped. The code also uses "slot" for an item of an index, which this file calls an *index entry*.
- A *fill value* is what a column holds in the rows that were written before the column was added.
- A *chunk* is a record that holds a run of a table's rows. Its *fence* is the highest row id it may hold, and is part of its key.
- A *large* value is a TEXT or BLOB value in a record of its own.
- An index entry may begin with a *prefix*, which is 8 bytes made from the first column's value. The prefix settles most comparisons without a read of the row.
- A *lease* is a small commit of its own that reserves a run of row ids for a client.
- The *cache of probed rows* keeps the rows that index searches read. It is off by default. Each transaction, view and merge has its own.

A refused commit is one of three things:

- A *serialization failure* means that another commit changed something this one relied on. Running the transaction again can cure it.
- A *constraint violation* means that a unique key is taken. Running the transaction again gives it again.
- A violation *with no detail* means that the commit was not made through the handle, that its log does not read, or that the merge function lacks a collation that an index uses.

## Where the design is

| Part | Document |
| --- | --- |
| Keys, row ids, indexes, the log and the merge | `docs/table-model-plan.md`, sections 4 to 10 |
| Rows in chunks | `docs/chunked-rows-plan.md`, sections 1 and 3 |
| Changing a schema, and building an index beside other writers | `docs/schema-change-plan.md`, sections 4 to 8 |
| Index names and the constraint mark | `docs/sql-layer-plan.md`, sections 6 and 7 |
| The batch calls | `docs/sql-writes-plan.md`, section 5 |
| Statistics | `docs/sql-statistics-plan.md`, sections 3 to 5 |
| What a search reads (`Table::search_reads`) | `docs/sql-heuristics-plan.md`, section 5 |
| Counting a range (`index_count`) | `docs/sql-counts-plan.md`, section 3 |
| Reading chosen columns, and values from index entries | `docs/sql-new-reads-plan.md`, section 13 |
| Comparing by a collation, and a collation's end function | `docs/sql-expressions-plan.md`, section 6, and `docs/sql-functions-plan.md`, section 9 |
| Uploads, references and longest values | `docs/sql-server-plan.md`, sections 7 and 10 |
| Stopping a call | `docs/sql-stop-plan.md`, section 5 |

The table model's plan describes a table's rows as one record. The chunked rows replaced that part. All these plans are built, and the Implementation notes of each say where the code departs from it.

## Writing a call of the handle

These rules are for the calls of `Tx`. A `View` only reads, and checks each `Table` it is given with `Checked`.

- **A call that is given a `Table` goes through `open`.** It refuses a table that is missing or has another schema, and a transaction that has ended. A call that is not given a `Table` asks `alive` itself.
- **A call checks everything it can refuse before its first edit, and makes all its edits inside `steps`.** A call refused before `steps` changes nothing, and the transaction goes on. A failure inside `steps` may leave half of the call in the transaction, so it ends the transaction. Every later call then fails with `Interrupted`, reads and `commit` included.
- A row must be placed before any other edit of its call. `Shape::place` decides which values go large, and refuses a row that is too long. This is why `insert` and `update` call it before they touch an index or the row id sequence.
- **Every key that a transaction edits must be covered by an entry of its log.** Off the head, the merge handles only what the log names, so it would drop any other edit without a word. `Covered::of` lists the keys that each kind of entry covers, and `commit` refuses an edit outside them as `Uncovered`. That error means a bug in the handle.
- A `Table` entry covers the table's indexes, but not its chunks. Only a `Row` entry covers them, or the `Drop` of the table. If `Table` covered them, a row missing from the log would go unnoticed.
- A call that writes rows removes them from the cache of probed rows. A change of schema removes the whole table from it.
- The handle is a `Snapshot` and never an `Edit`, so that no edit can bypass the log.

### Rows

- A single call and its batch call share their code: a single call is a batch of one. Two differences are kept. `update` takes the last value for a column named twice, where `update_rows` refuses it. `delete` returns `false` for a missing row, where `delete_rows` refuses it.
- A batch checks its unique keys as the whole batch will leave them. Rows may therefore swap or shift their keys.
- `update_rows` edits in three stages. It takes every moved row out of its indexes, then writes every row, then puts the moved rows back. Row keys are searched for in all but the second stage, so the batch's rows are removed from the cache of probed rows before, between and after those stages.
- `get` and `rows` show live columns only. `update` writes NULL in each dropped slot, so the large value of a dropped column goes when its row is next written.
- A row's version goes up once in a transaction, however often the transaction writes the row. The merge compares it with the version the transaction read.
- A row that is inserted and deleted in one transaction keeps its `Row` entry.
- `load_table` must write the same records that inserting the rows one by one would.

### Row ids

- A lease moves the head. A transaction that needs one part way is therefore off the head when it commits. `Db::reserve_ids` leases ahead of time to avoid that.
- `insert_rows` takes its ids after all its checks, with one lease at most in the usual case. If the lease fails, or the insert is stopped before its first edit, the ids go back to the cache.
- A lease checks that the table is on the head under the same name, but not that its schema is the same. A transaction that has altered a table must still be able to lease ids for it.
- A lease that ends in doubt is made again, since the worst result is a wasted run of ids. If the last attempt is in doubt, the error is `LeaseInDoubt` and not `InDoubt`. The caller could otherwise resume the lease and take it for its own commit.

## Chunks of rows

- **Nothing may rely on where the chunks are cut, only on their fences.** The handle and the merge may cut at different limits, and two commits may cut the same rows differently.
- **A question about "the table's rows" must be asked of every chunk.** Use `rows_keys(table)` with `unchanged_range` and `take_range`. A check of one chunk would be wrong, and nothing would show it.
- A row's chunk is the first record at or after `chunk_key(table, row)`. A change to a chunk's rows never changes its key. No chunk is empty.
- Only writes use the limit on a chunk's length. The code that opens a table to write rows sets it with `Shape::cutting_at`: `Tx::open`, `load_table` and `merge_table`.
- Code outside `store.rs` reaches rows only through `Shape`.
- `decode_body` reads a whole row, and `decode_body_of` reads chosen slots. They must refuse the same damaged rows.

## Schemas

- **A change of schema writes no row.** A stored row says how many slots it was written with, and a slot that it lacks reads as the column's fill value or NULL.
- Slot `i`, counted from 0, always holds the column with id `i + 1`. Dropped columns count towards the limit of 4,024 slots.
- A change of schema returns a new `Table`, and the old one is refused from then on.
- `Schema::follows_from` is the merge's check that one schema comes from another by the handle's own changes. A new kind of change must be added there too, or the merge refuses it.
- The first change of schema in a transaction adds 1 to `SCHEMA_CHANGES`. Two changes of schema made from the same base therefore conflict, even on different tables.
- An index's name is unique in the partition, not only in its table. `INDEX_NAMES` records the names. Only a change of schema may write that record, because the merge takes it from the proposal whenever `SCHEMA_CHANGES` is unchanged.
- A call that makes an index looks for its name before it reads a row of the table.
- A transaction that builds an index on an existing table may write no rows of it, before the build or after (`BuildWithRows`). The merge refuses a log that has both.
- The *constraint mark* says that a primary key or a unique key made an index. The model enforces nothing by it. The SQL layer refuses to drop such an index.

## Indexes and collations

- **The comparison reads the rows of the table.** A row must leave an index while the table still holds its old values, and enter it once the table holds the new ones.
- `Table::search_reads` tells the SQL planner how many rows a search reads. It repeats the rules of the comparison in `index.rs`, so a change to one must reach the other. A test holds them together through `compared_rows`.
- `Table::entry_value` says which indexes give their first column's value without a read of the row. It must agree with `value_of_prefix`, which makes the value from the prefix. A prefix of all zeros can stand for several values, so its value is given as unknown except for a BOOLEAN.
- `Collations::compare` is the order that indexes keep. The SQL layer compares with it, so that a comparison and an index always agree. It is public because the SQL layer calls nothing of the model that is `pub(crate)`.
- The clients and the partition servers must have the same collations. If the merge lacks a collation that an index uses, it refuses the commit with no detail.
- A collation's order and its prefix function must never change once an index uses them. Nothing can check this. A collation may also have an *end function*, which lets the SQL layer read a `LIKE` pattern as a range of an index. It gives a string that is above every string beginning with a given stem. Nothing can check that either, so it is for the collation's author to keep.
- `Collations::with` and `with_prefix` leave the collation without an end function. `with_stem_end` adds it afterwards.

## Large values, uploads and references

- `Shape::load_within` is the one place where a large value is read whole. It checks the length first.
- **Code that reads a value for an index calls `load_key`, and other reads call `load`.** `load_key` allows up to `MAX_INDEXED`. `load` allows what the transaction set with `set_most_loaded`.
- `Value::Stored` is a BLOB whose bytes are not in memory. It is either an upload to be written, or a reference that a read gave.
- An upload is stored by `engine::Tx::adopt`, which an `Edit` does not have. `Shape::put_placed` therefore only notes the record, and the handle's `put_row` and `put_large` store it.
- `Storable` refuses what cannot be stored, before any edit. It refuses a reference, an upload for another partition, an upload into an indexed column, and a value too long for an index.
- A reference is good only in the transaction or view that gave it, and only until the transaction writes the row again. The transaction notes each row it writes for this, since the row's version goes up only once and cannot show a second write. It starts to note rows when it gives its first reference.
- Two values are boxed for their size. `Value::Stored` is, so that every `Value` stays small. The chosen columns in `Rows` are, because they made a stack frame of the SQL layer too large. The test `depth` then overflowed.

## Statistics

- Only `analyze` and `analyze_all` write a table's statistics. Writes of rows and changes of schema leave them as they are, so they age.
- A new index has no statistics until the table is analysed again. Those of a dropped index are skipped when they are read.
- An analysis holds the indexed values of every row in memory until it ends.
- `analyze_all` reads every table before it writes any record. A call that is stopped while it reads therefore writes nothing.
- The merge never refuses a commit because of statistics. It drops the commit's `Stats` entry if the head has changed the statistics or dropped the table. It looks for the table in the merged tree, not in the head, because one commit may create a table and analyse it.

## The merge

The comment at the top of `merge.rs` gives every step. The comment at the top of `handle.rs` gives the entries of the log and their order.

- The merge refuses a commit whose stamp is not its base's index. This catches a commit made with a bare `engine::Tx`, whose log would be the base's.
- The order of the entries matters. An `Alter` or a `Stats` after the first `Table` entry is a violation with no detail.
- The rows of a table are merged in one of two ways. If the head left all its chunks alone, the merge takes the table's changed chunks and indexes whole. Otherwise it replays each row in four passes. **Both ways must give the same rows, indexes and large values**, though they may cut the chunks differently. A test turns the first way off to compare them.
- An index built while other commits wrote its table is brought up to date in the merge, which is called the *catch-up*. It finds the changed rows in the logs of the commits between the base and the head.
- The user chose the limits of the catch-up: 512 changed rows for an index with prefixes and 32 for one without. They bound the whole merge, not each index. Past them, or past `CATCH_UP_LOG_BYTES` of logs, the commit is a serialization failure of the table. It is one too if the partition server sent no entries between, which it does past its own limit (`max_between`).
- If the catch-up meets a value that is too long for an index, the commit is a serialization failure of that row. The build is refused when it is run again on the head.
- The merge does not check `INDEX_NAMES` against the schemas.
- A commit loop on this model uses `tables::worth_another_attempt`. The model library's function of the same name would run a constraint violation again.

## Stopping

- `Tx::stoppable` runs calls that another thread can stop with a flag. `steps` looks at the flag just before the first edit. A stop before that changes nothing, and a stop after it ends the transaction.
- An insert looks at the flag before it takes row ids too, so that a stopped insert makes no lease.
- A lease that has begun is not stopped, and nor is a commit. `commit` removes the flag before it writes the log.

## Where things are

All of these are in `src/model/tables/`, except the first.

- `tables.rs`: the layout of the keys, `Table`, `Chosen`, the limits and `Error`.
- `value.rs`: `Type`, `Value` and the encoding of a row.
- `store.rs`: `Shape`, which reads and writes rows, chunks and large values.
- `schema.rs`: `Column`, `Index`, `TableDef`, `Schema` with its encoding, and `Collations`.
- `catalog.rs`: the names of the tables and of the indexes, and the table ids.
- `index.rs`: `Ix`, which is an index ready to use, its comparison, and `Probes`, which is the cache of probed rows.
- `lease.rs`: the leases and the cache of row ids.
- `handle.rs`: `Db`, `Tx`, `View`, the log's entries, `Covered` and the commit.
- `merge.rs`: `Tables`, which is the merge function, and `Rejection`.
- `stats.rs`: the statistics record and the analysis.

## Tests

The comment at the top of each file in `tables/tests/` says what it covers.

- **Chunks are cut at 64 bytes in this crate's tests**, and at 4,096 outside them. A table of a few rows then has several chunks. A test that needs the real limit sets it with `with_chunk_max(CHUNK_MAX)`, on the `Db` and on `Tables`. `MAX_INDEXED` is smaller in tests too.
- `support.rs` has the helpers. `setup_tables` and `reference_cmp` are in `crate::test_support`, since the SQL layer's tests use them too. `reference_cmp` is the order of an index, written apart from the code it tests.
- Two tables of one partition cannot share an index's name, so a test's second table names its indexes differently.
- `chunks.rs` and `fullness.rs` depend on the rules for cutting and joining chunks. `fullness.rs` requires chunks to stay at least so full, and a change to those rules can take them below that.
- `faults.rs` is the model test: clients run against a model while partition servers stop and start.
- The `forget_` calls of `Tx` leave entries out of the log, for the tests of coverage.
- The load tool has four scenarios for this model: `tables`, `tables-writers`, `catch-up-reads` and `index-build` (`.claude/rules/load-tool.md`).
