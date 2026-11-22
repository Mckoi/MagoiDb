# Changing a table's schema: design plan

This is a plan for changing a table of the table model (`db::model::tables`) after it
is created: adding and dropping a column, and building and dropping an index. It
extends `docs/table-model-plan.md`, whose section 5 left all of this out. That plan is
called "the table plan" below, and its sections "table plan, section N".

Unlike the table plan, this one changes code below the model: the partition service's
`Evaluate` message, `Proposal`, and two calls of the model library (section 9).

It does not plan the SQL layer that would turn `ALTER TABLE`, `CREATE INDEX` and
`DROP INDEX` into these calls. The parser already reads those statements
(`docs/sql-schema-plan.md`).

Decisions that came from you are marked **(decided)**. Everything else was my choice,
and the ones that matter are listed in
[Assumptions to confirm](#assumptions-to-confirm). You answered them all on 22
November 2026, and each is marked **(agreed)** where the plan states it. Every name
in this plan was my choice, and you accepted them.

**Status:** written on 22 November 2026, against `8992e07`, from a design discussion
with you the same day, and built the same day, all eight steps: the
[Implementation notes](#implementation-notes) give each step's report, the numbers,
and the limits you chose from step 1's. Every assumption is answered, the same day:
ten accepted as written and two changed. An added column may be NOT NULL, with a
fill value (3), and every change of schema conflicts with every other (6). Two
questions followed from those answers, and are answered too
([Assumptions to confirm](#assumptions-to-confirm)). Build step 1 is a
measurement and a gate. Section 15 says which statements about the code I checked and
which I did not.

Fourteen things are easy to miss:

- **No row is written again when a schema changes.** Each row says how many columns
  it was written with, and a column added later reads in it as the column's fill
  value, or NULL (section 4).
- **A dropped column keeps its place for the life of the table.** Rows written before
  the drop still hold its value, so the schema keeps its type. A table can have 4,024
  columns over its life, dropped ones counted (section 4).
- **A dropped column's values stay stored** until each row is next written. Dropping
  a column writes the schema record and the schema count, and nothing of the rows
  (section 5).
- **An added column that is NOT NULL takes a fill value** **(decided)**: what the
  column holds in every row written before it. It is kept in the schema and never
  changes. It is not a default: an insert still gives every value (section 5).
- **Every change of schema conflicts with every other** **(decided)**, whichever
  tables they are on. One of the two is run again (section 7).
- **Building an index is the client's cost** **(decided)**. The client reads every
  row, sorts, and writes the index record. The merge takes that record by graft
  (section 8).
- **The merge reads the entries between the base and the head** **(decided)**, which
  the partition service has never let a merge function do. Only an index built beside
  other writers reads them (sections 8 and 9).
- **The merge fixes only the rows other commits changed during the build**: two row
  reads and up to two index searches for each (section 8).
- **The catch-up is bounded by two counts, not by a clock.** A merge that runs past
  `evaluate_timeout` is not rejected: the commit ends in doubt. So the merge counts
  the entries and the rows first, and answers a serialization failure over either
  limit (section 8).
- **A build has an hour.** A base is too old an hour after the first commit that
  followed it. A build that takes longer on a busy partition can never commit, and
  each try is a whole build (section 8).
- **A transaction that builds an index on a table writes no rows of it**
  (section 5).
- **Every read checks the table handle.** Today only writes do (section 5).
- **Every change of schema changes the schema record's bytes.** The `Table` assertion
  and the whole-table path both rest on it (section 7).
- **A commit loop must fetch the table again.** After another client's change of
  schema, the handle a loop holds is refused at every call (section 5).

## 1. Terms

The table plan's terms stand. These are added:

| Term | Meaning |
| --- | --- |
| **Slot** | A column's place in a stored row. A table's slots are numbered from 1 in the order the columns were made, and the number is the column's id. A slot is never removed or used again. |
| **Live column** | A column that has not been dropped. The handle's calls show live columns only. |
| **Dropped column** | A column whose slot the schema still holds, marked dropped, so that rows written before the drop can be read. |
| **Fill value** | What an added column holds in a row written before the column was added. Kept in the schema. |
| **Schema count** | A record that every commit which changes a schema adds 1 to. |
| **Alter** | A transaction's change to the schema of a table that was in its base: any of the four calls of section 5. |
| **Build** | Making the record of a new index from the rows a table has. |
| **Entries between** | The entries of the partition's log after a commit's base and up to the head. |
| **Changed rows** | The rows of one table that the entries between inserted, updated or deleted. |
| **Catch-up** | The merge bringing a built index in line with the head's rows, by fixing the changed rows. |

## 2. What was decided

From your messages of 22 November 2026:

- **What it must do** **(decided)**: "a table can have a new column added or removed
  after creation, and indexes can be added or removed."
- **Copy and catch up, with the cost on the client** **(decided)**, in your words:
  "the merge function shouldn't have to rebuild the index in full in the case of
  concurrent writes. It should be able to copy the index record, which is very cheap
  in this system, then catchup with any rows added. Most of the cost of creating the
  index should be incurred on the client."
- **The merge reads the entries between** **(decided)**: "What about if the merge
  function fetches the write set record for all the snapshots in the commit log
  between now and when the index create started as a special case?" In `tables` that
  record is the log (`LOG`): the model has no write set, and each commit's log names
  the rows it wrote (table plan, section 9). This is an exception to a rule recorded
  for the partition service, that a merge function "compares the base, the head and
  the proposal only, never the entries in between".
- **An added column may be NOT NULL, with a fill value** **(decided)**: answering
  assumption 3, you chose "NOT NULL with a fill value" over nullable columns only,
  and then that the value is for the rows that exist and is not a default for later
  inserts.
- **Every change of schema conflicts with every other** **(decided)**: answering
  assumption 6, you chose "Every schema change" over a conflict on the same table
  only, in line with your words of 21 November 2026 that "a Conflict being raised on
  concurrency schema changes would actually be desirable". You then chose a counter
  record as the way the merge sees it.

You also asked whether the version in each row could find the changed rows. It can,
by reading every row of the base and the head. Section 8 gives it as the other way,
and section 14 keeps it for later.

Carried over: nothing is deployed, so a format is changed in place, with no reader
for the old one (19 November 2026).

## 3. What stands in the way today

| Fact | Where | What follows |
| --- | --- | --- |
| A schema's column ids and index ids are never used again, and the schema stores the next of each. | `tables/schema.rs` | The schema's encoding is nearly ready. It lacks only a mark for a dropped column. |
| `Schema::add_index` checks an index against a schema, and is private to `define`. | `tables/schema.rs` | Building an index later reuses it. |
| A row's body has no count of columns. `decode_body` reads one value for each column of the schema, and refuses bytes left over. | `tables/value.rs` | No stored row reads under a changed list of columns. |
| Writes check the table handle against the transaction's tree (`Tx::open`). Reads do not: `get`, `rows`, `large` and the index reads use the handle's own schema. | `tables/handle.rs` | Safe only while a table's schema never changes. |
| A row commit asserts that its table's schema is as in its base (`LogEntry::Table`). | `tables/merge.rs` | A row commit beside a change of schema is already a serialization failure. |
| `Ix::record_of` sorts keys held in memory into an index record, and refuses a key a unique index would hold twice. `load_table` uses it. | `tables/index.rs` | A build is a scan and `record_of`. |
| An index search compares slots by reading their rows from the same tree as the index. | `tables/index.rs` | A catch-up cannot search an index whose rows have moved on (section 8). |
| A merge function is given the base, the head and the proposal. | `partition/merge.rs` | It cannot tell which rows changed in between. |
| Each entry's tree holds the log of its own commit. | Table plan, section 9 | The changed rows can be read from the entries between, given their roots. |
| The primary holds every entry's root in memory (`Log::root_at`). The worker is told three roots, in `Evaluate`, and never waits for the log service. | `partition/log.rs`, `partition/replicate.rs`, `partition/worker.rs` | The roots between have to ride in `Evaluate`. |

## 4. Columns and rows

### Slots

- **A table's columns are its slots**, in the order they were made. Slot `i` (from
  1) has column id `i`. `create_table` gives slots 1 to `n`, as it gives ids today,
  and `add_column` gives the next.
- **A dropped column keeps its slot.** The schema still holds its id, its type and
  its name, with a mark. Nothing else of it is used.
- **Live columns are what the handle shows**: `Table::columns`, the values `insert`
  takes and `get` returns, the names `update` and `large` accept. Their order is slot
  order.
- **A name is unique among live columns.** A dropped column's name can be given to a
  new column, which gets a new slot.
- **An index names its columns by id**, as today.

### The schema's encoding

A column's `nullable` byte becomes a flags byte, and a fill value may follow the
collation, changed in place:

```text
column = [id u16][type u8][flags u8][name][collation][fill value]
flags  = 1 nullable, 2 dropped, 4 has a fill value
```

The fill value is there only with its flag, encoded as a row holds a value of the
column's type, never large. `decode` refuses a column whose id is not its slot
number, a fill value that is not of the column's type, and an index that names a
dropped column.

### The row entry

The body gains a count of slots, after the version:

```text
entry  = [row id: 10 bytes, seven bits to a byte][escaped body] 0xFF
body   = [version: 5 bytes][slots: 2 bytes][null bits][values]
```

- **The count** is the number of slots the row was written with, in 2 bytes, seven
  bits to a byte, so the escape never lengthens it. It costs 2 bytes a row.
- **Null bits and values** are for that many slots, as today.
- **Reading.** A row with fewer slots than the schema reads, in each slot it lacks,
  the column's fill value, or NULL if it has none. A row with more slots than the
  schema is malformed. A dropped slot's value is read, to step over it, and not
  shown.
- **Writing.** A row is always written with every slot of the schema, so a slot it
  lacked holds the fill value itself from then on. A dropped slot
  is written NULL, and a large value the row held there is removed, with a `Large`
  entry in the log as for any other.
- **In memory** a stored row has a cell for each slot. The handle maps live columns
  to slots at its edge.

### Limits

- **4,024 slots a table**, dropped ones counted. A row of NULLs must fit in
  `MAX_ROW` with its null bits escaped: 10 bytes of row id, 5 of version and 2 of
  count leave 1,007, which is 503 bytes of null bits at two bytes each. Today's limit
  is 4,032 columns. `add_column` past the limit is refused, and nothing gives a slot
  back **(agreed)**.
- **A row that just fits may not fit after a column is added.** Written again, it
  has one more null bit, which can take a byte or two, and the fill value if the
  column has one. Its strings go large as they do today; a row with none left to
  move is refused `RowTooLong` at that write.
- **A TEXT or BLOB fill value is at most `INLINE_MAX` bytes** (255), so that the
  schema never holds a large one. Written into a row, it is placed as any value is.

### Why not write the rows again

The other choice is that `add_column` and `drop_column` write every row of the table
again, and the format stays as it is. That costs the whole rows record in one
transaction, and the merge can then take the record only if no other commit wrote the
table meanwhile. With the count of slots, both calls write two small records, the
schema and the schema count, and merge beside any row commit **(agreed)**.

## 5. The calls

```rust
use db::model::tables::{Column, Index, Type, Value};

let mut tx = db.begin()?;
let users = tx.table("users")?.expect("made earlier");

let email = Column::new("email", Type::Text).not_null();
let users = tx.add_column(&users, &email, &Value::text(""))?;   // the fill value
let users = tx.create_index(&users, &Index::new("by_email", &["email"]))?;
let users = tx.drop_index(&users, "by_name")?;
let users = tx.drop_column(&users, "photo")?;
tx.commit()?;
```

| Call | What it does | Refused |
| --- | --- | --- |
| `add_column(table, column, fill)` | Gives the column the next slot, with its fill value. Writes the schema. | A name a live column has (`DuplicateColumn`); a fill value of another type than the column's (`WrongValue`); NULL as the fill value of a NOT NULL column (`NotNull`); a TEXT or BLOB fill value over 255 bytes (`BadDefinition`); a collation as `create_table` refuses one; no slot left, or a smallest row that no longer fits (`BadDefinition`) |
| `drop_column(table, name)` | Marks the column dropped. Writes the schema. | No such live column (`NoColumn`); a column an index names (`ColumnInUse`, with the index); the last live column (`BadDefinition`) |
| `create_index(table, index)` | Checks the definition as `create_table` does, builds the index's record from the table's rows, and writes it and the schema. | As `create_table` refuses an index; a key a unique index would hold twice (`Duplicate`, with the first row); rows of the table written in this transaction (`BuildWithRows`) |
| `drop_index(table, name)` | Removes the index's record. Writes the schema. | No such index (`NoIndex`) |

- **Each returns the table's new handle.** The handle given is refused from then on
  (`TableChanged`), as any handle with another schema is.
- **Several changes commit as one entry**, with anything else the transaction did,
  but for the rule on builds below.
- **The fill value** **(decided)** is what the column holds in every row written
  before it. `Value::Null` gives none, and is refused for a NOT NULL column. It is
  kept in the schema and never changes: a change would alter what the rows already
  there hold. It is not a default: `insert` still takes a value for every live
  column.
- **An index reads a fill value like any other.** So a unique index on a column
  whose rows all read one fill value is refused `Duplicate`.
- **A transaction's first change of schema adds 1 to the schema count**: a
  `Sequence` at the system key `SCHEMA_CHANGES`, `u128::MAX - 4`, after `STAMP`,
  `LOG`, `CATALOG` and `TABLE_IDS`. That is any of the four calls, and
  `create_table`, `load_table` and `drop_table` (section 7).
- **A column an index names cannot be dropped** until the index is **(agreed)**.
  That includes a primary key's columns; the primary index can be dropped like any
  other.
- **`drop_column` removes nothing.** The values stay in each row until it is next
  written, and so do the column's large values' records. A row's delete removes them
  as it does today, and `drop_table` removes every key of the table **(agreed)**.
- **A build reads the transaction's own tree**: every row, and each large value in an
  indexed column. The keys are held in memory until the call ends, as `load_table`
  holds them, and the record is written in pieces of 1 MiB.
- **A transaction that builds an index on a table of its base writes no rows of that
  table**, before the build or after it: the second of the two calls is refused
  `BuildWithRows` **(agreed)**. Otherwise the proposal's index would hold the
  transaction's own rows at their new values while the merged tree still had the old
  ones, and the catch-up and the row replay would each have to know the other's rows.
- **A table the transaction created** takes all four calls with no such rule, and
  needs no log entry of its own: `Create` takes its schema as it ends. Its index
  keys are covered by its `Table` entry, which it has once it has had a row; with no
  row there is no index record, and removing a missing record or writing no bytes
  is not an edit (`Tx::edits`).
- **A call that fails part way** sets `interrupted`, as today's calls do.
- **The cache of probed rows** forgets a table at each of the four calls.

### Handles and reads

Every read checks the table handle against the tree's schema, as writes do: a table
that is not there is `NoTable`, and one whose schema is not the handle's is
`TableChanged`. A transaction or a view keeps the schemas it has checked, behind a
lock as the cache of probed rows is, so the first read of a table costs one read of
its schema record and the rest cost a comparison of pointers.

What goes wrong without the check, once a schema can change:

- `index_range` through a handle that still has a dropped index reads the removed
  record, and returns no rows and no error.
- A dropped column stays readable through a handle made before the drop.
- A row written after `add_column`, read through a handle made before it, has more
  slots than the handle knows and reads as malformed, not as `TableChanged`.

**A commit loop fetches the table inside the loop.** After another client's change
of schema, a transaction open on the table gets a serialization failure. Run again
with the old handle, its first call is `TableChanged`, which is not a rejection and
is not worth another attempt.

### What a call costs

| Call | On the client | In the merge, off the head |
| --- | --- | --- |
| `add_column`, `drop_column` | The schema and the schema count written | Both taken |
| `drop_index` | The same, and the index's record removed | The same |
| `create_index` | Every row read, the keys sorted in memory, the record written | If the head left the table's rows alone: a graft. Otherwise section 8's catch-up |

## 6. The log and coverage

One entry is added:

| Entry | Written for | An action or an assertion |
| --- | --- | --- |
| `Alter(table)` | Each table of the base that the transaction altered, once, after the `Drop` entries and before the first `Table` | Action: the table's schema becomes what the proposal has |

- **One entry a table, however many calls.** The merge finds what changed by
  comparing the proposal's schema with the base's **(agreed)**.
- **None for a table the transaction created**, and none for one it altered and then
  dropped: `Create` and `Drop` cover those.
- **Coverage.** `Alter(table)` covers the table's schema key, the key range of its
  indexes and the schema count. `Create` and `Drop` cover the count too. Without it a commit that only changed a schema is refused
  `Uncovered`.

## 7. The merge

On the head the answer is `Accept`, as today. Off the head, `Alter(table)` is
replayed in its place in the log, before any table's rows:

1. **No other commit changed a schema since the base** **(decided)**: the schema
   count must be as in the base (`unchanged`), or it is a serialization failure with
   table 0, as a clash on the catalog is today. Then the count is taken from the
   proposal. `Create` and `Drop` make the same check and take it too. It follows
   that the table's schema is as in the base.
2. **The new schema must follow from the old.** The same name and layout; every old
   slot there with the same id, type, name, collation, nullable flag and fill
   value, a dropped mark added or kept; new slots after them, each nullable or with
   a fill value; every index either as it was or gone; new indexes with ids from the
   old schema's next. Anything else is a violation with no detail: the handle did
   not write it.
3. **Take the schema** from the proposal.
4. **Each index that is gone**: remove its record.
5. **Each new index**: if the head left the table's rows record as in the base, take
   the index's record from the proposal. Otherwise, section 8.

Then the row entries, as today, with the schema the merged tree now has.

- **A log with row entries for a table whose alter builds an index** is a violation
  with no detail. The handle refuses it at the call.
- **Every change of schema conflicts with every other** **(decided)**: an alter, a
  create or a drop does not merge beside another, on the same table or not. The one
  that loses is a serialization failure, and goes through when run again. Creates
  and drops already conflicted with each other through the catalog. The schema
  count extends that to alters, which do not touch the catalog.
- **A lease merges beside an alter**: it needs only that the table is there.
- **The rule everything rests on, extended.** Every change of schema changes the
  schema record's bytes: a slot or an index is added, or a mark is set. So a row
  commit made before the change fails its `Table` assertion. And an index record
  changes only when a row of its table does or the schema does, so the whole-table
  path still takes a table whose rows record and schema the head left alone.

### What two clients see

Both begin from the same head. A commits first, then B.

| A does | B does | B's commit |
| --- | --- | --- |
| Adds a column to `t` | Inserts into `t` | Serialization failure, table `t`. Run again with the table fetched again, it goes through |
| Inserts into `t` | Adds a column to `t` | Merged. A's row reads the fill value in the new column, or NULL |
| Inserts into `t` | Drops a column of `t` | Merged |
| Inserts into `t` | Drops an index of `t` | Merged |
| Inserts into `u` | Builds an index on `t` | Merged: the index is taken whole |
| Creates table `x` | Builds an index on `t` | Serialization failure, the catalog. The build is done again |
| Inserts into `t` | Builds an index on `t` | Merged: the index is taken, and A's row put in |
| Updates row 1 of `t` in the column indexed | Builds an index on `t` | Merged: row 1 moved |
| Deletes row 1 of `t` | Builds an index on `t` | Merged: row 1 taken out |
| Inserts a row with a key another row has | Builds a unique index on that key | Constraint violation, the index and A's row |
| Writes more rows of `t` than the limit | Builds an index on `t` | Serialization failure, table `t` |
| Builds an index on `t` | Inserts into `t` | Serialization failure, table `t` |
| Adds a column to `t` | Adds a column to `t` | Serialization failure, the catalog |
| Adds a column to `t` | Adds a column to `u` | Serialization failure, the catalog. Run again, it goes through |
| Creates table `x` | Adds a column to `t` | Serialization failure, the catalog |
| Adds a column to `t` | Creates table `x` | Serialization failure, the catalog |
| Adds a column to `t` | Inserts into `u` | Merged |
| Drops `t` | Alters `t` | Serialization failure, the catalog |
| Alters `t` | Drops `t` | Serialization failure, table `t`: a drop checks its table first |
| Alters `t` | Leases ids of `t` | Merged |

### What a commit can end as

The table plan's answers stand (its section 11). Two reasons are added:

| Answer | Added reason |
| --- | --- |
| Serialization failure | It changed a schema, and so did another commit since its base. It built an index, and the catch-up was over a limit or the partition sent no roots |
| Constraint violation | It built a unique index, and a row another commit wrote holds a key another row has |

The details are as they are: table 0 for a clash of schema changes, the table with
row 0 for a build over a limit, and the table, the new index and the row being put
in for a constraint violation.

## 8. Building an index beside other writers

### On the client

`create_index` scans the table's rows in its own tree, gathers each row's key and
id, sorts them and checks a unique key with `Ix::record_of`, and writes the record.
This is all of the build's cost that grows with the table.

### In the merge

Step 5 of section 7, when the head changed the table's rows record. The index's
record in the proposal is in the order of the base's rows. The merged tree has the
head's rows.

1. **Find the changed rows.** For each entry between, and the head, read its log and
   keep the row ids of the `Row` entries for this table, each once. Every entry was
   judged by this merge function, which refuses a commit without its own stamp, so
   each holds the log of its own commit.
2. **Read each changed row** from the proposal, which has it as the build saw it,
   and from the merged tree, and work out its key in the new index on each side. A
   row whose key is the same on both sides, or that is on neither, needs nothing.
3. **Find the slot of each row to take out**, by a search of the proposal's index
   that reads the proposal's rows.
4. **Take the index's record** from the proposal, and remove those slots by
   position, the highest first.
5. **Put in each row the head has** with its key there. A unique index that already
   holds the key for another row is a constraint violation, with the table, the
   index and the row.

- **Why step 3 searches the proposal.** A search compares the key against slots by
  reading those slots' rows. On the merged tree, another changed row would be read
  with the head's values while its slot still sits where the base's values put it,
  and the search could miss. In the proposal the index and the rows agree. By step 5
  every slot left belongs to a row the head did not change, or to one already put in
  with the head's values, so the merged tree is in order.
- **This is passes 2 and 4 of the row replay** (table plan, section 10), for the new
  index alone, with pass 2's reads coming from the proposal. `Ix` gains a search
  that gives a slot's position, and a removal by position.
- **The searches of step 3 keep no cache of probed rows**, or one of their own: a
  changed row has other values in the proposal than in the merged tree.
- **The cost** is one log read for each entry between, and for each changed row two
  row reads and up to two index searches. An index with a prefix in its slots
  settles most comparisons without a row read; one without reads a row at each
  (table plan, section 8).

### The limits

- **Two counts**: the entries between, and the changed rows. Over either, the merge
  answers a serialization failure with the table, and the client builds again from a
  later base.
- **Why counts.** A job that runs past `evaluate_timeout` (30 seconds) is answered
  `Failed`, sent again, and the commit ends `InDoubt` after `commit_timeout`: it is
  not rejected (table plan, section 11). The merge function has no clock. So it
  counts while it reads the logs, and stops before its first edit.
- **The numbers come from step 1's measurement**, and you set them **(agreed)**.
  The limit on entries between is the partition server's, since it decides how many
  roots to send (section 9). The limit on changed rows is the model's, and may need
  to differ for an index without a prefix.
- **What the numbers there are suggest**, as an estimate and not a measurement. On
  the second machine at a million rows, a row by id took 1.7 ms, and an index read
  0.8 ms with an INTEGER prefix, 5 ms with a TEXT prefix and 18 to 64 ms without
  one (table plan, step 4). A changed row is two row reads and up to two searches:
  about 5 ms with an INTEGER prefix, and 40 to 130 ms without a prefix. In 30
  seconds that is a few thousand rows against a few hundred. The worker's block
  cache is not the client's, so step 1 measures it. Every other commit of the
  partition waits while a catch-up runs, so the limits belong well under the
  timeout.
- **A build that keeps losing.** On a table written faster than a client can build
  and commit, every try can end over a limit. This plan gives no second way
  **(agreed)**. A build also loses to any change of schema in the partition
  committed while it ran, on any table, and is then done again whole. That follows
  from every change of schema conflicting with every other, and from your premise
  that one admin client makes them.
- **`max_base_age`.** A base is refused `BaseTooOld` once the first commit after it
  is more than an hour old. A build that takes longer than that beside any other
  writer cannot commit, whatever the catch-up does, and each try is a whole build.

### The other ways to find the changed rows

| Way | Cost in the merge | What it needs |
| --- | --- | --- |
| The logs of the entries between (this plan) | A log read for each entry between | The roots between, sent to the worker |
| Compare each row's id and version in the base and the head | Both rows records read whole | Nothing new |
| A journal of row ids, appended by every row commit | The journal's new bytes | A record a table, written by every row commit |
| A tree call that lists where two versions of a record differ | The leaves that differ | A new call in `btree` |

## 9. The entries between

The partition service's rule becomes: a merge function compares the base, the head
and the proposal, and may read the entries between them **(decided)**.

- **`Evaluate` gains the roots between**: the root of each entry after the base and
  before the head, oldest first. An entry whose root is the root before it is left
  out; a no-op entry is one. Over the server's limit it carries none, and says so.
- **The primary fills them from its log** when it builds the message
  (`evaluate_message`), which it does again at each resend.
- **`Proposal` gains them**: `between`, `None` when the message carried none. With
  it `Proposal` stops being `Copy`.
- **`Merge` gains `between()`**: an `At` for each entry between and then the head,
  oldest first, or `None`.
- **`model::log` gains a read**: a log at any `At`, decoded entry by entry in pieces
  of 64 KiB, as `replay` reads the proposal's. A log that does not decode is a
  violation with no detail.
- **It is general.** The partition service knows no type, so it sends the roots for
  every type. `HeadOnly` and `named` ignore them **(agreed)**.
- **What an ordinary commit pays**: 17 bytes for each entry it is behind. A frame of
  2 MiB holds about 123,000 roots, which is not the bound that matters: the time to
  read that many logs is.
- **After a change of primary** the new primary has the same log, so the roots are
  there. Nothing is kept in a worker's memory.
- **Pruning old snapshots**, when it is built, must keep every entry a base can
  still reach. `max_base_age` bounds that.

## 10. What it guarantees, and what it does not

- **An index built beside writers is whole**: it holds every row of the entry it is
  committed in, in order, and a unique one holds no key twice.
- **A schema is part of a snapshot.** A view of an earlier entry reads that entry's
  schema and its rows with it.
- **A dropped column's bytes are not gone.** They stay in every row not written
  since, in the records of its large values, and in every earlier entry.
- **Changes of schema are not checked against reads**, as nothing is (table plan,
  section 12).

## 11. Tests

In `src/model/tables/tests/`, on a `SimCluster` with small caps, with the tests of
the lower layers beside their code.

- **The codec**: a row read under a schema with more slots; a dropped slot of every
  type stepped over; a row with more slots than the schema refused; the count beside
  bodies full of `0xFE` and `0xFF`.
- **The schema**: flags read back as written; what `decode` refuses; the limit of
  4,024 slots; a dropped column's name given again.
- **The calls**: what each refuses, with nothing changed; a handle made before a
  call refused after it, at writes and at every read; several calls in one
  transaction; the calls on a table created in the same transaction.
- **Rows across a change**: after random adds and drops, every row reads as a model
  in memory has it; a row written after a drop has lost the dropped value and its
  large value's record.
- **Fill values**: of every type; a row written before the column reads it, and
  holds it once written again; what `add_column` refuses; an index built on a
  filled column, and a unique one refused.
- **The schema count**: each pair of create, drop and alter from one base, on one
  table and on two, ends with one committed and the other a serialization failure
  that goes through when run again; a row commit beside each merges.
- **A build against inserts**: `create_index` on a table gives the record that
  declaring the index at `create_table` and inserting the same rows gives, byte for
  byte, as `load_table` is tested.
- **Coverage**: an alter alone commits; a handle made to leave out `Alter` is
  refused `Uncovered`.
- **Every row of section 7's table**, run on a partition.
- **The catch-up against a serial run**: for a build merged beside random inserts,
  updates and deletes, the merged index is the one the build gives when made alone
  on the head. Both forms of slot, and a unique index.
- **The limits**: a build over each is a serialization failure, with nothing
  edited; a partition that sends no roots.
- **The entries between**: the roots a merge function is given, on a `SimCluster`,
  with no-op entries, after a change of primary, and over the limit
  (`partition_tests`); `Evaluate` on the wire; a log read at an entry between
  (`model/tests/`).
- **The model test with faults** (`tables/tests/faults.rs`) gains clients that
  alter.
- **A deliberate break for each rule**: the count of slots ignored on reading; a
  fill value read as NULL; a dropped slot shown; the schema count not checked for an
  alter; the check on reads dropped; step 3 searching the merged tree; the slots
  removed lowest first; the changed rows of one entry between left out; the unique
  check of step 5 dropped; the index taken with no catch-up. Each must fail a test.

## 12. Files

| File | Change |
| --- | --- |
| `src/model/tables/value.rs` | The count of slots in a row's body |
| `src/model/tables/schema.rs` | The flags byte, fill values, slots and live columns, the four changes to a stored schema, "follows from" |
| `src/model/tables/store.rs` | `Shape` over slots; a row with fewer slots read |
| `src/model/tables/index.rs` | A search that gives a position; removal by position |
| `src/model/tables/handle.rs` | The four calls, `add_column`'s fill value, the schema count added to by them and by `create_table`, `load_table` and `drop_table`, `LogEntry::Alter`, coverage, the check on reads |
| `src/model/tables/merge.rs` | The schema count checked and taken for `Create`, `Drop` and `Alter` (in `take_catalog`), the replay of `Alter`, the catch-up, its limit |
| `src/model/tables.rs` | `SCHEMA_CHANGES`, `Error::ColumnInUse`, `Error::BuildWithRows` |
| `src/model/tables/catalog.rs` | The schema count, which a create and a drop add to |
| `src/model/merge.rs`, `src/model/log.rs` | `Merge::between`, the read of a log at an `At` |
| `src/partition/merge.rs` | `Proposal::between` |
| `src/partition/replicate.rs`, `src/partition/worker.rs`, `src/partition.rs` | The roots between in `Evaluate`, and the server's limit |
| `src/wire/message.rs` | `Evaluate`'s encoding |
| `src/bin/load/` | A scenario for steps 1 and 7 |

**This plan changes `src/partition`, `src/wire` and `src/model`**, which the table
plan's section 14 ruled out for its own work. Nothing under `src/magoi`,
`src/btree` or `src/collections` changes. If a step finds it needs a change there,
it stops and asks.

## 13. Build order

One step at a time, each ending with the three checks and a report.

1. **Measure. A gate.** On the second machine, before anything is changed: the time
   to read the log of each of a run of entries, cold, as the catch-up will, for runs
   of a hundred, a thousand and ten thousand entries. And, read as the catch-up
   will read them, a row from two entries and a search of an index with a prefix
   and of one without, at a million rows. The table plan's numbers are a client's
   (its step 4), or a whole merged commit of one row, about 22 ms of the worker's
   time at 100,000 rows (its step 7); neither is this. I propose the two limits
   from the result, and you decide: the limits, and whether the logs are still the
   way.
2. **Slots.** The flags byte, fill values in the schema and in reading, the count
   in the row, `Shape` and the handle over slots. No new call. The formats change in place, and every test that is there
   passes.
3. **The check on reads.**
4. **The calls, on the client, and `Alter`.** The four calls, the schema count (for
   creates and drops too), the log entry, coverage, and steps 1 to 4 of section 7's
   replay. A new index is taken when the
   head left the table's rows alone, and is a serialization failure otherwise.
5. **The entries between.** `Evaluate`, `Proposal`, `Merge::between`, the log's
   read. No model uses them yet.
6. **The catch-up**, with its limit.
7. **The tests of the whole, and numbers**: section 7's table, the model test with
   faults, the deliberate breaks, and a load tool scenario on the second machine: a
   build at ten thousand, a hundred thousand and a million rows, and a build merged
   beside writers, each for an index with a prefix and one without. You confirm the
   limits from them.
8. **Tidy-up.** `CLAUDE.md` ("Plans not built yet", the guide's table of what to
   keep current); the rules files for the table model, the partition service (the
   rule of section 9) and the data models; the client guide: `tables.md` (the calls
   and errors, rows, indexes, commits at the same time, costs, what it does not do,
   the rule on fetching the table), `introduction.md` section 7, and
   `merge-functions.md` for `Proposal`, `Merge::between` and the log's read.

## 14. Later

Not part of this plan:

- **Defaults**: a value for a column an insert leaves out. A fill value is not one.
- **Renaming** a table, a column or an index. A column's or an index's new name
  would be a change to the schema record alone.
- **Changing a column's type or collation.**
- **Dropping a column with its indexes** in one call.
- **Reclaiming a dropped column**: a call that writes every row again, and one that
  removes its large values' records. The second wants the removal of a key range in
  the tree (table plan, section 16).
- **A second way for a build that keeps losing**: the comparison of versions, or
  the tree call, of section 8's table.
- **The SQL layer**: `ALTER TABLE`, `CREATE INDEX` and `DROP INDEX` on these calls.
  `DROP INDEX name` names no table, and an index's name is unique in its table only
  (`docs/sql-schema-plan.md`, section 10).
- **Checked reads**, which the entries between would also serve (table plan,
  section 16).

## 15. What I checked in the code

Read for this plan, on 22 November 2026:

- `decode_body` reads a value for each type given, refuses null bits past the last
  column and bytes left over, and no count is stored (`src/model/tables/value.rs`).
- The schema's encoding, `define`'s checks, and that `add_index` is private
  (`src/model/tables/schema.rs`).
- `Tx::open` is called by `insert`, `update` and `delete`; `get`, `rows`, `large`
  and `index_in` use `table.shape()` and `table.schema` unchecked
  (`src/model/tables/handle.rs`).
- The log's entries and their codes 0 to 5, `Covered::of`, and `commit`'s order
  (`src/model/tables/handle.rs`).
- The merge: the stamp, the `Table` assertion, `Drop` walking the table's keys, the
  whole-table path and the four passes (`src/model/tables/merge.rs`).
- `Ix::compare` reads a slot's row through `row_key` from the snapshot it is given;
  `take_out_as` removes by the position its search found; `record_of` sorts and
  checks a unique key; the cache of probed rows is by table, row and column position
  (`src/model/tables/index.rs`).
- `Proposal` is `Copy` and holds three snapshots (`src/partition/merge.rs`).
- `Evaluate`'s fields and encoding; an `Option<u128>` takes 17 bytes; a frame is
  2 MiB (`src/wire/message.rs`, `src/wire.rs`).
- The worker decodes `Evaluate` from a frame, answers a late job `Failed`, and
  waits for nothing but its block client (`src/partition/worker.rs`).
- `evaluate_message` is given the log, and is called at the first send and at each
  resend; `Log::root_at`; `base_age` counts from the first commit after the base
  (`src/partition/replicate.rs`, `src/partition.rs`, `src/partition/log.rs`).
- `Merge::at` is private, and `replay` reads the proposal's log only
  (`src/model/merge.rs`, `src/model/log.rs`).
- `Tx::edits` notes nothing for an edit of no bytes or the removal of a missing
  record (`src/magoi/tx.rs`).
- The numbers of the table plan's steps 4 and 7, in its Implementation notes.

Not checked:

- That a view of an entry can read `LOG`, which step 1's measurement needs.
- How many places copy a `Proposal`.
- `FixedList`'s removal by position, beyond its use in `take_out_as`.
- The timeouts, the hour of `max_base_age` and the rule that a late job ends in
  doubt, which are taken from `CLAUDE.md` and the table plan.
- `Sequence`, which the schema count is: what it gives for a record that is not
  there. `u128::MAX - 4` is free in `src/model/tables.rs`, which I did read.

## Assumptions to confirm

**Your answers.** On 22 November 2026 you answered all twelve, asked as questions,
and two more that your answers raised:

- **Accepted as written:** 1, 2, 4, 5 and 7 to 12.
- **Changed (3):** you chose "NOT NULL with a fill value". `add_column` takes a
  value, kept in the schema, that the column holds in every row written before it.
- **Changed (6):** you chose "Every schema change". An alter conflicts with any
  other alter, create or drop made since its base, on any table.
- **Raised by 3:** asked whether the fill value is also a default for later inserts,
  you chose "Existing rows only".
- **Raised by 6:** asked how the merge sees another change of schema, you chose a
  counter record, the schema count, over an alter writing the catalog again.

Each is marked **(agreed)** or **(decided)** where the plan states it. The list below
is as it was asked, with 3 and 6 as they stood before your answers. Each was my
choice. Where there was another, it is given.

1. **No row is written again**: a row stores its count of slots, a column added
   later reads NULL, and a dropped column keeps its slot (section 4). *The other
   choice:* `add_column` and `drop_column` write every row again, and conflict with
   every writer of the table.
2. **Dropping a column writes the schema only.** Its values and its large values'
   records stay until each row is next written (section 5). *The other choice:* the
   drop removes the large values' records, by walking their keys on the client and
   again in the merge, as `drop_table` does for a table.
3. **An added column is nullable.** `NOT NULL` waits for defaults.
4. **A column an index names cannot be dropped** until the index is. *The other
   choice:* the drop takes the indexes with it.
5. **The calls are on `Tx`, with one `Alter` entry a table**, and the merge compares
   schemas to find what changed (section 6). *The other choices:* a call on `Db`
   with a commit of its own, as `reserve_ids` is; or an entry for each change.
6. **An alter conflicts only with another change to the same table's schema, or its
   drop.** Alters of different tables merge, and an alter merges beside a create.
   *The other choice:* every change of schema conflicts with every other, as creates
   and drops do. On 21 November 2026 you wrote that "a Conflict being raised on
   concurrency schema changes would actually be desirable". Creates conflict because
   two at once take the same table id. Alters of different tables share nothing, so
   I left them to merge; say if you would rather they conflict.
7. **A transaction that builds an index on a table of its base writes no rows of
   it** (section 5). *The other choice:* allow it, and answer a serialization
   failure off the head when the head changed the table's rows.
8. **The roots between ride in every `Evaluate`, for every type**, up to the
   server's limit (section 9). *The other choice:* only for a type that asks, which
   needs the registry to say so.
9. **Over a limit, a build is a serialization failure**, and this plan gives no
   second way to find the changed rows (section 8).
10. **Step 1 is a gate, and sets the two limits.** No number is proposed here.
11. **4,024 slots for the life of a table**, with no call that gives one back.
12. **The names:** `add_column`, `drop_column`, `create_index`, `drop_index`,
    `LogEntry::Alter`, `Error::ColumnInUse`, `Error::BuildWithRows`,
    `Proposal::between` and `Merge::between`.

## Implementation notes

### Step 1: the measurement, and your decision (22 November 2026)

Built: the load tool's `catch-up-reads` scenario (`src/bin/load/catch_up.rs`), before
anything else changed. It loads one table of a million rows with an INTEGER index
with a prefix (`k`) and a TEXT index without (`t`), commits 10,000 entries of one
writer, each updating one random row's `t`, and then reads as the catch-up would, each
run on a block client whose cache is the worker's 16 MiB and starts empty (one idle
client set, and a view held open while the run takes its first, so that the run's
client is new). "Cold" is that cache: the servers' page cache may hold the blocks,
which were just written, as it would for a catch-up of entries committed during a
build. That a view of an entry reads its `LOG` is checked by the run, which finds in
the logs exactly the rows it updated.

Run on the second machine, syncing on (the disk probe 3.2 MB/s before and 3.1 after;
`~/db_work/results/catch-up-reads.txt` there):

| Read | p50 | p99 | Per entry |
| --- | --- | --- | --- |
| The views of the last 100 entries alone | 18 µs | 27 µs | 19 µs |
| ... and their logs | 106 µs | 197 µs | 111 µs |
| The views of the last 1,000 alone | 13 µs | 28 µs | 14 µs |
| ... and their logs | 824 µs | 1.60 ms | 787 µs |
| The views of the last 10,000 alone | 35 µs | 62 µs | 38 µs |
| ... and their logs | 867 µs | 1.66 ms | 907 µs |
| A changed row read at two entries | 3.04 ms | 15.7 ms | |
| A search of `k`, with a prefix | 2.72 ms | 8.27 ms | |
| A search of `t`, without | 71.4 ms | 140 ms | |

So a log costs about 0.9 ms once the entries outrun what the cache holds (the last
hundred share most of their branches), and a changed row about 8.5 ms with a prefix
(two row reads and two searches) and about 145 ms without. A view of an entry is the
client's round trip to the partition server, which the worker does not make.

**Your decision** (22 November 2026), from the limits I proposed: 4,096 entries
between (about 3.7 seconds of log reads), 512 changed rows for an index with a prefix
(about 4.4 seconds) and 32 for one without (about 4.6), so a catch-up at its worst
takes about 8 seconds of the worker's 30; and the logs stay the way the merge finds
the changed rows. They are `partition::MAX_BETWEEN` (the default of
`PartitionServerConfig::max_between`), `tables::CATCH_UP_ROWS` and
`tables::CATCH_UP_ROWS_PLAIN` (the defaults of `Tables::with_catch_up_limits`).

### Step 2: slots (built 22 November 2026)

Built as section 4 says, with these choices:

- **The schema** (`schema.rs`) holds `slots: Vec<Slot>`, each a column, a dropped
  mark and a fill value, and works out `live` (the live columns, which
  `Table::columns` returns) and `live_slots` (each live column's slot) whenever it is
  made or decoded. A column's id is its slot's number, so the stored `ids` list is
  gone (`Schema::id_of`). `position(name)` finds a live column's slot. `check_row`
  takes a value for each live column, and `expand` turns them into a value for each
  slot, NULL in a dropped one. `MAX_SLOTS` is 4,024, worked out from `MAX_ROW` as
  section 4 says.
- **`decode` refuses** a column id that is not its slot's number, a next column id
  that is not one past the last slot (both always hold, since slots are never given
  back), a flag past the third, a fill value that does not read as its type, is the
  large mark or is over 255 bytes, and an index that names a dropped column.
- **The row codec** (`value.rs`): `encode_body` writes the count after the version;
  `decode_body(body, types, fills)` reads it, refuses a count over the schema's or a
  byte of `0x80` or more, checks the null bits past the row's own last slot (not the
  schema's), and fills the slots the row lacks. A value's encoding is shared with the
  schema's fill values (`encode_value`, `decode_cell`).
- **`Shape`** gains each slot's fill value (`Shape::with_fills`; `Shape::new`, which
  the store's tests use, gives none). `Shape::values` and `load_all`, which returned a
  value for every slot, are test-only now: the handle's `get` and `rows` return the
  live columns alone, and never read a dropped column's large value.
- **`update`** writes NULL in each dropped slot, so a dropped large value's record is
  removed by `put_placed` as any other, with a `Large` entry.

Tests: the codec's (a row read under more slots with and without fill values, a row
with more slots refused, the count beside escaped bytes at every count up to 4,024, a
value of every type stepped over), and the existing tests whose byte arithmetic the
two bytes moved: the widest table of NOT NULL BOOLEANs is now 895 columns (was 896),
the most nullable columns 4,024 (was 4,032), and three store tests' rows two bytes
shorter. A null bit at byte 5 of a body is now at byte 7.

### Step 3: the check on reads (built 22 November 2026)

`Tx` and `View` keep a `Checked` map of table id to schema behind a mutex; a write's
`open` and every read (`get`, `rows`, `large`, `index_from`, `index_range`,
`index_len`, `index_at`) check the handle against it, reading the schema record the
first time and comparing pointers after. Two existing tests asserted that a read of a
dropped table found nothing; they now expect `NoTable`, as the plan says.

### Step 4: the calls, the schema count and `Alter` (built 22 November 2026)

Built:

- **The four calls** on `Tx` (`add_column(table, column, fill)`, `drop_column`,
  `create_index`, `drop_index`), each checking the handle, working out the new schema
  (`Schema::with_column`, `without_column`, `with_index`, `without_index`) so that a
  refusal changes nothing, then writing it with any index record in one `steps`
  (`Tx::alter`). Each returns the new handle and forgets the table in the cache of
  probed rows.
- **`SCHEMA_CHANGES`** (`u128::MAX - 4`), added to once by a transaction's first
  change of schema: the four calls, `create_table`, `load_table` and `drop_table`.
- **`LogEntry::Alter`**, code 6, `[6][table u32]`, one for each table of the base
  altered and not dropped, after the `Drop` entries. Coverage: `Alter` covers the
  schema key, the index key range and the count; `Create` and `Drop` cover the count.
- **The merge**: `take_catalog` checks and takes the count too; `Alter` is replayed in
  place (`replay_alter`): the count, `Schema::follows_from` (section 7, step 2, and
  also distinct live column names and index names), the schema taken, a dropped
  index's record removed, a new index taken if the head left the table's rows record
  alone and otherwise a serialization failure of the table (step 6 replaces this with
  the catch-up). A `Table` entry for a table whose `Alter` built an index is a
  violation with no detail: the merge enforces the rule on builds itself, as well as
  the handle.
- **`Error::ColumnInUse { column, index }`** and **`Error::BuildWithRows(table)`**.

Departures:

- **A lease checks the table's name, not its schema.** `lease::prepare` compared the
  head's schema with the handle's, so an insert into a table the transaction had just
  altered, which leases ids on the head, was refused `NoTable`. It now refuses only a
  table missing from the head or under another name (a handle whose id went to
  another table, which the existing test checks). The insert itself still checks the
  handle against the transaction's tree.
- **`with_column` checks the column's name length**, as `create_table` does
  (`BadDefinition`); the plan's table lists the other refusals only.

Tests (`tables/tests/alter.rs` and `alter_merge.rs`): what each call refuses, with
nothing pending after; a stale handle refused at every write and read, in the
transaction, a view and a later transaction, and a view of an earlier entry reading
the schema of then; several calls as one entry with one `Alter` and the count added
to once; the four calls on a table created in the transaction, with and without rows;
40 random transactions of adds, drops, inserts, updates and deletes against a model;
a row written after a drop losing the value and its large record; fill values of
every type, read, held once written, indexed, and a unique index refused; a built
index equal to a declared one byte for byte for seven indexes of both forms with large
values; the rule on builds and rows; coverage (`Tx::forget_alter`, test-only, makes
the commit `Uncovered`); an insert after an alter leasing and merging. In the merge:
twelve pairs of create, drop and alter from one base, the second a serialization
failure of the catalog (of the table for a drop after an alter of it) and through when
run again; a row commit beside each kind, in both orders; drops and a build on
another table's base merging beside rows; a build losing to a create elsewhere, and a
row commit after a build of its table refused; a lease beside an alter both ways; the
merged log keeping `Alter`; and seven schemas or logs the handle would not write,
after a control written by hand that goes through. Until step 6, a build beside a
commit that wrote its table's rows was a serialization failure of the table.

### Step 5: the entries between (built 22 November 2026)

Built as section 9 says:

- **`Evaluate`** gains `between: Option<Vec<Option<u128>>>`, encoded after `proposal`
  as a tag (0 none, 1 some), a `u32` count and each root as an `Option<u128>`. The
  decoder refuses a count larger than the bytes left.
- **The primary** fills it in `evaluate_message`, at the first send and at each resend,
  from `roots_between(log, base, head, limit)` (`partition/replicate.rs`): each entry
  after the base and before the head whose root differs from the one before, `None`
  past `limit`. **`PartitionServerConfig::max_between`** is the limit, `MAX_BETWEEN`
  (4,096) by default; `validate` refuses one whose `Evaluate` would not fit in a
  frame.
- **`Proposal::between`**: `Option<Vec<Snapshot>>`. `Proposal` is no longer `Copy`;
  `Merge::new` clones it, and fifteen test literals gained `between: None`.
- **`Merge::between()`**: an `At` for each entry between and then the head, oldest
  first, a root equal to the one before it left out (so a head that is a no-op entry
  is not listed twice), `None` when the job carried none.
- **`model::read_log(at, key, f)`** reads a log at any `At` in pieces of 64 KiB, with
  `replay`'s violations; a missing record has no entries.
- **One change outside the plan's list**: `PartitionServer::ready_primary` returns its
  reply boxed, because `Evaluate` made `Message` larger than clippy's limit for an
  error variant (`result_large_err`).

Tests: `partition_tests/between.rs` (a recording merge function on a cluster of
three: the roots after a change of primary, with the new primary's no-op entry left
out, from a base, from the entry before the no-op and from the no-op itself; over the
limit no roots, at the limit all; the largest `Evaluate` the settings allow fits in a
frame, one more root is refused); `Evaluate` with none, empty and three roots on the
wire; `model/tests/log.rs` (`Merge::between` with a repeated root and one equal to the
base's, each log read in every piece size, a stop from the reader, a missing log, a
log cut inside an entry, no roots).

### Step 6: the catch-up (built 22 November 2026)

Built as section 8 says, in `tables/merge.rs`:

- `replay_alter` catches up each new index when the head changed the table's rows
  record: `changed_rows` reads the log of each entry between and the head and keeps the
  table's `Row` ids, stopping at the limit; `catch_up` reads each changed row from the
  proposal and from the merged tree, finds the slots to take out by
  `Ix::position_of` on the proposal, takes the record, removes them with
  `Ix::remove_at` highest first, and puts each row in with the merged tree's key,
  after `holder`'s unique check.
- **The limit for a transaction that builds several indexes on one table** is the
  smallest of theirs, and the changed rows are read once for all of them.
- **A row the build left out** (its slot not found in the proposal's index) is a
  violation with no detail: the handle's build cannot leave one out.
- **No cache of probed rows** in the catch-up's searches, either side.
- `Tables::with_catch_up_limits(prefixed, plain)` sets the limits; the defaults are the
  constants of step 1.

Tests (`tables/tests/catch_up.rs`): section 7's rows for a build (an insert, an update
of the indexed column, a delete, each its own commit, for four indexes of both forms,
the merged record equal byte for byte to a build alone on the head); a unique build
beside a duplicate, a constraint violation naming the index and the row, and beside a
swap of two keys, merged; 21 rounds of builds of seven forms beside one to four random
commits, the merged index equal byte for byte to a build alone on the head, or, for a
unique one, a constraint violation with a duplicate on the head (a run: 18 merged);
and the limits (two changed rows with a prefix and one without pass, one more each
fails; a row written twice counts once; two indexes in one transaction take the
smaller limit; more entries between than the partition sends fails; each failure
commits nothing; a build again from the head goes through).

### Step 7: the tests of the whole, and numbers (22 November 2026)

**Section 7's table, row by row:**

| Row | Test |
| --- | --- |
| Adds a column to `t` / inserts into `t` | `alter_merge::a_row_commit_merges_beside_changes_of_schema` |
| Inserts into `t` / adds a column to `t` | the same |
| Inserts into `t` / drops a column, or an index, of `t` | `alter_merge::drops_and_builds_merge_beside_rows` |
| Inserts into `u` / builds an index on `t` | the same |
| Creates `x` / builds an index on `t` | `alter_merge::a_build_loses_to_a_change_of_schema_anywhere` |
| Inserts into, updates or deletes row 1 of `t` / builds an index on `t` | `catch_up::a_build_merges_beside_writes_to_its_table` |
| Inserts a duplicate key / builds a unique index | `catch_up::a_unique_build_beside_a_duplicate_is_a_constraint_violation` |
| Writes more rows than the limit / builds | `catch_up::a_build_over_a_limit_is_a_serialization_failure` |
| Builds an index on `t` / inserts into `t` | `alter_merge::a_build_loses_to_a_change_of_schema_anywhere` |
| Adds a column to `t` / to `t`, to `u`; creates `x` / adds a column; adds a column / creates `x`; drops `t` / alters `t`; alters `t` / drops `t` | `alter_merge::every_change_of_schema_conflicts_with_every_other` |
| Adds a column to `t` / inserts into `u` | `alter_merge::a_row_commit_merges_beside_changes_of_schema` (the alter of `u` beside an insert into `t`) |
| Alters `t` / leases ids of `t` | `alter_merge::a_lease_merges_beside_an_alter` |

**The model test with faults** (`tables/tests/faults.rs`) has, one round in three, a
client that alters one of the two tables: builds an index of one of four forms (TEXT
with a prefix, BLOB with a prefix, BLOB and INTEGER, INTEGER without a prefix), drops
it, or adds an INTEGER column with a fill value or none. The model keeps each table's
added columns (the fill value pushed onto its rows) and its built index, whose order
the check compares with the model's rows like the others'. A row client whose table an
alter changed earlier in the round must be a serialization failure of the table. A
run: 17 alters, 5 builds merged beside the round's row commits, beside 101 accepted
commits, 37 serialization failures and 9 commits in doubt.

**The deliberate breaks**, each made by hand, run against `tables::` and restored
(`breaks.py` in the session's scratchpad; restored files written again, so cargo saw
them): each failed at least two tests.

| Break | Tests that failed |
| --- | --- |
| The count of slots ignored on reading | 10, the codec's two among them |
| A fill value read as NULL | 8 |
| A dropped slot shown | 5 |
| The schema count not checked for an alter | 2: the pairs, and a build losing to a create |
| The check on reads dropped (a view's six) | 3 |
| Step 3 searching the merged tree | 4, the faults test among them |
| The slots removed lowest first | 3 |
| The changed rows of the first entry between left out | 5 |
| The unique check of step 5 dropped | 2 |
| The index taken with no catch-up | 5 |

**The numbers** (`index-build`, `src/bin/load/build.rs`), on the second machine,
syncing on (the disk probe 2.5 MB/s before and 2.9 after;
`~/db_work/results/index-build.txt` there). One table, an INTEGER index with its
prefix (`k`) and a TEXT index without (`t`), each built alone, and beside one writer
changing 500 rows (`k`) or 30 rows (`t`) in the indexed column, one a commit:

| Rows | Index | The build | Its commit, alone | Its commit beside the writer | A write |
| --- | --- | --- | --- | --- | --- |
| 10,000 | `k` | 25.8 ms | 17.8 ms | 176 ms | 10.3 ms |
| 10,000 | `t` | 16.9 ms | 12.7 ms | 70.0 ms | 11.0 ms |
| 100,000 | `k` | 155 ms | 48.8 ms | 772 ms | 10.4 ms |
| 100,000 | `t` | 398 ms | 25.6 ms | 261 ms | 9.2 ms |
| 1,000,000 | `k` | 1.92 s | 430 ms | 2.50 s | 15.3 ms |
| 1,000,000 | `t` | 2.86 s | 182 ms | 1.02 s | 14.7 ms |

What I read in them, for your confirmation of the limits:

- **The catch-up costs less than step 1 suggested.** At a million rows, 500 changed
  rows with a prefix took about 2.1 seconds more than the commit alone, about 4 ms a
  row against step 1's 8.5; 30 rows without a prefix about 0.84 seconds, 28 ms a row
  against 145. The worker's cache holds the branches the catch-up's reads share, which
  step 1's separate client did not. So at the limits a catch-up takes about 2 seconds
  with a prefix and 1 without, well under the 8 seconds the limits were chosen for:
  they could be raised, about two times with a prefix and four without, for the same
  worst case. I left them as you chose.

**Your decision** (22 November 2026), from these numbers: the limits stay as they are,
4,096 entries between, 512 changed rows with a prefix and 32 without **(decided)**,
and so does the 16 MiB bound on the logs read that the review added.
- **A build's commit alone grows with the index**: 430 ms for `k`'s 16 MB at a million
  rows, the record's upload, against 14 ms for a one-row commit.
- **The client's build** is the scan and the sort, 1.9 to 2.9 seconds at a million
  rows, about `load_table`'s cost a table.

### Step 8: the tidy-up (22 November 2026)

- `CLAUDE.md`: the plan moved to the built list; the guide's table of what to keep
  current names `CATCH_UP_ROWS`, `CATCH_UP_ROWS_PLAIN`, the 4,024 slots,
  `max_between`, `read_log`, `Proposal::between`, `Merge::between` and the two new
  scenarios.
- The rules files: the table model's (`.claude/rules/tables.md`), the partition
  service's (the rule of section 9, `roots_between`, `Proposal`, the new tests), the
  data models' (`Merge::between`, `read_log`) and the load tool's.
- The client guide: `tables.md` (a new section 6 on changing a schema, with its own
  two-client table and the limits, the four calls and two errors in section 3, rows
  and the 4,024 columns, the build costs in section 9, what it does not do, three
  rules; sections 6 to 10 became 7 to 11, and the two references to them in
  `introduction.md` and `transactions.md` follow), `introduction.md` section 7, and
  `merge-functions.md` section 1 and the `Merge` calls (`Proposal`, `between`,
  `read_log`). Section 6's snippet was compiled and run as written on a local system
  (a throwaway example, deleted after).

### After the review (22 November 2026)

Two reviewers read the work, one the merge and partition side, one the client side
and the stored formats. Neither found a bug in the catch-up's results, the conflict
rules, the codec or the handle. I judged each finding on its merits:

**Fixed:**

1. **The limits did not bound the merge's time** (the merge side's one risk). The
   limit was the smallest over a transaction's new indexes, but each index was caught
   up in full, each altered table read the logs again, and a log was read whole
   however many rows of other tables it named. So a transaction that built many
   indexes, or one off the head of a commit that wrote many rows elsewhere, could run
   past `evaluate_timeout` and end in doubt instead of being refused. Now one
   `Budget` a merge reads the logs of the entries between once, for every table, and
   each index caught up spends its changed rows over its form's limit, the merge one
   whole at most (in integers: a row with a prefix costs the plain limit, a row
   without the prefixed limit, out of their product). The logs read are bounded too,
   at 16 MiB (`tables::CATCH_UP_LOG_BYTES`, `Tables::with_catch_up_log_bytes`), as
   many as 4,096 logs of a 4 KiB leaf each: a number of mine, not measured, which you
   kept **(decided)**. A table whose changed rows pass the larger limit is kept as "over", so
   the memory is bounded too.
2. **An `Alter` after a `Table` entry** was not refused, though the handle never writes
   one: now a violation with no detail, as the module's documentation says of rows
   beside a build.
3. **A new index with a collation the function lacks** was taken whole when the head
   left the table's rows alone, and failed only at the table's next row merge. Now
   every new index is made ready (`Ix::of`) before either path, a violation with no
   detail. `Create` still behaves the old way, as it did before this plan.
4. **`Evaluate`'s decoder** reserved room for as many roots as the count said (up to
   the frame's bytes, 32 each in memory); it now reserves at most 4,096 and grows.
5. **An index built and dropped again in one transaction** kept the table refusing
   row writes (`BuildWithRows`), though the merge finds no new index. The handle now
   keeps the ids built on each table and forgets one when it is dropped.
6. **The schema count was added before `catalog::create`**, so a create refused for
   running out of table ids left the transaction interrupted. It is added after.

**Not changed:**

- A `delete` of a missing row in a table the transaction built on is refused
  `BuildWithRows`, not `Ok(false)`: it is a write call, and the rule is stated of
  calls.
- A handle equal to the checked one but another `Arc` (each `Tx::table` makes one) is
  compared by value at each call, and `Table::shape` is built at each call. Correct,
  and cheap for the schemas the tests use; a table of thousands of columns would pay
  for it. Left for later.
- Index ids are never given back, so 65,534 builds and drops on one table exhaust
  them, as slots never come back.
- `follows_from` does not refuse two new indexes with one id; `decode` and the handle
  never make one, and only a schema written by hand could.

**Added after the review**: the tests of each fix (`catch_up::the_limits_bound_the_whole_merge`,
`two_builds_on_a_new_column_and_large_values_are_caught_up`, the gaps the merge side's
reviewer named; `alter::an_index_built_and_dropped_again_lets_rows_be_written`,
`a_create_refused_for_table_ids_edits_nothing`;
`alter_merge::an_alter_out_of_place_or_with_an_unknown_collation_is_a_violation`), and
`alter_merge::an_alter_and_rows_of_its_table_merge_by_the_four_passes`, which no test
had covered: an alter and rows of its table in one commit, merged row by row beside
another's insert. Each fix's break, made as the ten above were, fails its test:
| Break | Tests that failed |
| --- | --- |
| The budget not shared across indexes and tables | 1, `the_limits_bound_the_whole_merge` |
| The log bytes not bounded | 1, the same |
| An `Alter` after a `Table` entry allowed | 1, `an_alter_out_of_place_or_with_an_unknown_collation_is_a_violation` |
| The collation not checked when an index is taken whole | 1, the same |
| A build dropped again still blocking rows | 1, `an_index_built_and_dropped_again_lets_rows_be_written` |
| The schema count added before the catalog | 1, `a_create_refused_for_table_ids_edits_nothing` |

The ten breaks of step 7 were run again beside them, and each still fails two or more
tests (up to twelve now).
