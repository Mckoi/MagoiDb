# A table's rows in chunks: implementation plan

A table's rows are one record today, and finding a row in it is a binary search over byte positions: some 27 probes at a
million rows, most of them in a different leaf. The tree finds a *record* by its key in one walk. This plan cuts the rows
into records of about a leaf each, *chunks*, whose keys are row ids, so that the walk finds the row.

```text
  today      (table, rows, 0)                      every row of the table, in row id order
  this plan  (table, rows, 71)                     rows 1 to 71
             (table, rows, 140)                    rows 72 to 140
             (table, rows, 18446744073709551615)   every row after 140
```

On the development PC, a table of 1,000,000 rows in the single shape, a prototype against today's tree (section 8):

| | Today | Chunks |
| --- | ---: | ---: |
| A row by id | 411 to 413 µs | 110 to 114 µs |
| An index search and its row | 820 to 836 µs | 271 to 272 µs |
| Commit of one update | 1.51 to 1.54 ms | 1.02 to 1.04 ms |
| A full scan | 627 to 632 ms | 593 to 594 ms |
| A full scan after 150,000 updates | 764 to 773 ms | 814 to 856 ms |

**Status:** written on 22 December 2026 against `71bd643`, and built by 23 December, but for step 6 (`repack`), which you
left unbuilt at its gate ([Implementation notes](#implementation-notes)). You confirmed its eleven
[assumptions](#assumptions) the same day, ten as written and 11 with a change of yours. You asked for it after an
investigation of hash maps, which found that sorted chunks keyed this way read as few blocks as hash buckets do and keep
the order.

In short:

1. **Only the rows record changes.** Indexes, large values, the schema and every public call of `tables` stay as they are.
   Nothing changes in the block servers, the wire or the tree's stored blocks. The log gains one entry, for step 6 alone.
2. **The tree gains two reads** (section 2): a cursor that begins at the first record from a key on and goes on into the
   next record, and a walk that lists the records of a key range that differ between two versions.
3. **`Shape` hides the rest** (section 3). The handle and the merge reach rows through it already.
4. **Old directories are not read**: the layout is changed in place, as `AGENTS.md` says.

Seven things are easy to miss:

- **A chunk's key is a fence, not its last row's id.** It is the highest id the chunk may hold, so removing or adding a
  row never renames a record. The last chunk's is `u64::MAX`.
- **Scans need the cursor.** With a walk from the root for each chunk, my first model read them 8 to 9 times slower.
- **The merge asks whether the head left "the rows record" alone.** Asked of one chunk, that is wrong and silent: with the
  mistake made on purpose, no test failed at chunks of 4,096 bytes, and one at 200 (section 7).
- **Where a chunk is cut decides how full the table stays.** Clients hold leases of 256 row ids, so their inserts land
  among each other's. Cut about the middle, four clients left chunks 61% full; cut after the new row, 84%.
- **Coverage must stay with the `Row` entries.** Every `Table` entry comes with rows, so covering the chunks by it looks
  the same, and would hide a row that the log leaves out, which the coverage check is there to find.
- **The tree tidies small leaves only within a record**, so joining small chunks falls to `Shape`.
- **The planner's prices were measured on today's rows** (section 6). A walk no longer beats reads by id as early.

## 1. The layout

- **A chunk** is the record at `chunk_key(table, last)`, that is `[table u32][kind 2][part 0][last u64]`. `part` and `low`
  are unused in this kind today.
- **What it holds**: row entries as today, in row id order, each ended by its `0xFF`. `value.rs` does not change.
- **Which rows**: those whose id is above the fence before it and at most its own. So the chunk that holds row `r`, or
  would, is the first record at or after `chunk_key(table, r)`.
- **`CHUNK_MAX`**, 4,096 bytes, the default leaf. `Shape` carries the limit, given by `Db` and by `Tables` as the cache
  of probed rows is, so that tests can lower it (section 7); nothing public sets it. A chunk over it is cut, unless it is
  one row. A row's entry is at most 1,025 bytes, so a chunk holds at least three rows before it is cut.
- **No empty chunk**: a record of no bytes does not exist. If the last chunk goes, rows past the last fence find none, and
  the next insert makes a chunk at `u64::MAX` again.
- **An empty table** has no chunk.

Nothing relies on where the cuts are, but on the fences alone, so a client and a merge may cut differently.

## 2. What the tree gains

Both read branches as the calls there do, and store nothing.

**A cursor from a key, and on** (`cursor.rs`):

- `BTree::cursor_from(key)` and `cursor_from_at(at, key)`: a cursor on the first record at or after `key`, `None` if
  there is none. One walk, where `next_key_after` and then `cursor` are two.
- `Cursor::next_record(&tree) -> bool`: on to the next record in key order, keeping the path. The record's end is found
  along the path, and a branch read to find it is kept as a spare, so a scan over many records reads each branch and leaf
  once.
- A cursor on the working tree that finds its place again after an edit does so by the key it is on.

`engine` passes them on: `Snapshot::record_from(key) -> Option<Record>` and `Record::next_record`. `record_from` has a
default over `keys` and `record`, and `Tx`, `View`, `Merge`, `At` and the models' handles give their own. `named`'s must
end before the system keys, as its `keys` does, and so must a `Record` it gave.

**The records that differ** (new `btree/changed.rs`): `changed_records_at(a, b, range, most)` lists, in key order, the
first `most` keys of the range whose records two flushed versions store differently.

- It walks both versions together and passes over a subtree that is the same block in both, as `same_record_at` does. So
  it reads what the versions do not share, and no leaf.
- A record cut into holes differently counts as different. `same_record_at` joins neighbouring holes and is exact; rows
  have none, and an answer of "different" is always safe here.

`Merge` gets `unchanged_range(range)`, which asks for one, and `take_range(range)`, which takes from the proposal each
record that differs from the base. This is `docs/remaining_work.md`'s "walk that lists the records that differ between
two trees".

## 3. The store (`store.rs`)

- **Finding a row**: `record_from`, the chunk read whole, a search of its bytes in memory by halving. A chunk that does
  not end in `0xFF`, or an entry that does not decode, is `Malformed` at that chunk's key.
- **Writing a row**: one overwrite, or a delete and an insert, inside the chunk, as today. Then the cut, if it is too
  long.
- **Cutting** a chunk in two. The lower part gets a new key and the upper keeps its own:

  | The row written | Cut |
  | --- | --- |
  | New, the chunk's last | Before it, so that rows arriving in order leave full chunks |
  | New, among others | After it, so that the lease it belongs to goes on in a chunk of its own |
  | One that grew | At the first row's end past the middle |

  The lower part's fence is the upper's first id less 1, the highest it can be, so that the ids still to come of a lease
  fall there. A part still too long is cut again: rows are up to a quarter of a chunk.
- **Joining**: a removal that leaves a chunk below half looks at the next one's length, and puts its own rows in front of
  it where the two fit in `CHUNK_MAX`. This is near the rule the tree has for leaves. The chunk before is not looked at:
  it saved 1 to 2% of the chunks in section 5's runs, and needs another tree call.
- **Scanning**: `Rows` holds the `Record`, the chunk's bytes and its place, and goes on by `next_record` until a key past
  the table's rows.
- **Loading** (`load_table`): the entries cut at the last row that fits, a record for each. It builds the same chunks as
  inserting the rows in order does.

## 4. The handle and the merge

- **Coverage**: a `Row` entry covers `rows_keys(table)`, every chunk's key, where it covered the one record.
- **The merge**: `Drop`, `Alter` with a new index and `merge_table` ask `unchanged_range(rows_keys(table))`. The
  whole-table path takes the chunks that differ, where it took one record whole. The four passes do not change: they
  write rows through `Shape`, on the head's chunks.
- **No new rejection, and none lifted**, but by a repack (section 5): the merge works by rows and versions, so two
  commits that cut the same chunk merge as they do now.
- **`drop_table`** walks and removes each chunk: 42 to 44 ms for 21,000 chunks, 0.3 ms today, and as much in a merge, on
  the partition's one worker. I would leave it; removing a range of keys in one edit is in `docs/remaining_work.md`
  already.

## 5. Fragmentation

Chunks after heavy random change of 100,000 rows, 100 changes a commit, on the prototype with section 3's rules. Today's
leaves are from an earlier model over the real `BTree`, of 60,000 rows and 50 changes a commit: a guide, not the same run.

| Changes | Chunks full | Leaves full today |
| --- | ---: | ---: |
| Every row updated about once, its length changed | 58% | 61% |
| As many rows deleted as there were, each with a new one at the end | 70% | 77% |
| Four of five rows deleted | 66% | 81% |
| Four clients inserting in turn, 20 rows a commit | 84% | not measured |

**What scans cost after change**, against today's tree on the development PC. Many blocks were probably not
sealed yet when these were read, and a block server answers those one allocation at a time, so the times say less than the
fullness does:

| Changes | Today | Chunks |
| --- | ---: | ---: |
| 1,000,000 rows, 150,000 updates in three commits | 764, 773 ms | 814, 856 |
| 100,000 rows, as many deleted, each with a new one at the end | 40 ms | 47 |
| 100,000 rows from four clients in turn | 221 ms | 235 |
| 100,000 rows, as many updates | 135 ms | 36 |

I do not know why today's tree is the slower in the last.

**`Tx::repack(table, from, chunks)`** (step 6) writes up to `chunks` chunks again, full and in order, from row id `from`,
and returns the row id to go on from, `None` at the end. So a table is repacked in transactions as short as the caller
likes. It logs a new entry, `Repack(table)`, which covers the table's chunks and comes before the first `Table`, as
`Stats` does. The merge treats it as it treats `Stats`: the chunks are taken if the head left the table's alone, and
otherwise the entry is dropped and the head's chunks stay, which is right, since a repack changes no row. It is never
refused itself, and the caller is not told that its work was dropped. A transaction that repacks a table and also writes
its rows has both entries, and the `Table` entry's merge stands for both.

It has a cost to others: to the merge, a repacked table is one whose rows changed. A `DROP TABLE` that began before it is
refused, an index being built catches up or is refused, and row commits that began before it take the four passes.

## 6. The SQL layer

No change to a plan's form, a row, an order or an error. Its prices are now off, and the ones that look at rows matter:

| Price | Set for | Expected |
| --- | --- | --- |
| `BY_LENGTH` (`WALK_FACTOR`), a row by id in rows walked: 64, 90, 107 | When ids are read one by one | Much lower: the walk costs the same and a row by id a quarter to a seventh |
| `PROBE`, a search's comparison that reads a row: 28 to 1,700 | An index with no prefix | Lower |
| `SEARCH_BY_LENGTH`, a search its prefixes settle | Every index | The same |

Prices left too high are not wrong answers. They keep a walk, or a held table, where reads by id now win. Step 5 measures
them again with the parts of `tests/costs.rs` that set them, and you set them at its gate.

The layer also makes the rows record's key itself, for the error of an index that names a missing row. It becomes the key
of the chunk that would hold the row.

## 7. Tests

The setup that the tests of `tables` and SQL share lowers the limit to 64 bytes, so that a table of a few rows has
several chunks and every such test crosses cuts and joins. `tests/costs.rs`, the fullness tests and one run of the faults
model keep 4,096. 200 is not small enough: section 4's question asked of the last chunk alone failed one more test there,
and eight at 64, among them the faults model and four of `rows_merge`.

- **`cursor`**: `cursor_from` and `next_record` against `next_key_after` and a new cursor, over random trees, stored and
  working, with records of holes, of one byte and across branches; the reads counted for a scan; an edit between two
  calls; a failure at each read. The btree model test keeps a cursor walking the whole tree.
- **`changed`**: against `same_record_at` of every key, over the model test's versions and random ranges; `most`; the
  reads counted where one record of many changed.
- **`store`**: a model of rows against a `BTreeMap`, random writes, removals and scans from every id, and a check after
  each step: ids ascending, above the fence before and at most their own, no chunk empty, none over the limit with two
  rows, and the last fence. Each kind of cut and join by hand, and a row at id `u64::MAX`.
- **Loading** against inserts in order, every chunk the same, at both limits.
- **`rows_key` goes**, so that every test that names it stops compiling and is written again over `rows_keys`. On the
  prototype it is the last chunk's key, and `indexes`' comparison of a load with inserts, `rows_merge`'s of its two paths
  and `replay`'s and `store`'s of an empty table passed by looking at the last chunk alone.
- **Merge**: two commits in chunks apart, in one chunk, and both cutting it; a chunk the head removed, cut and joined; a
  build and a drop beside a row in a chunk that is not the last.
- **Fullness**: section 5's four workloads, each held to a least share.
- **Changed by design**, the four that fail on the prototype: the key's bits in `keys`; the damaged record in `store` and
  `indexes`, which must damage the chunk that is read; and the key `reads` expects of a missing row (section 6).
- **`repack`**, if step 6 is built: rows the same and chunks full after it, whole and a piece at a time; beside a row's
  commit, a drop and a build, each way round.

**Deliberate breaks**, each seen to fail a named test: the fence set to the lower part's last id; the cut's two halves
swapped; a scan that stops at a chunk's end; `next_record` leaving the old key; a subtree passed over when only its size
is the same; `unchanged_range` asking of the last chunk alone; a removed chunk not taken; coverage of the last chunk
alone; a join that does not remove the lower chunk.

## 8. What I measured

A prototype in a copy of the tree, some 390 lines, without `repack` and with no change to the planner's prices.
Development PC, release builds, the single shape with syncing on, rows of about 64 bytes with one INTEGER index, the 16
MiB block cache. Two runs of each tree, taking turns; medians. The 100,000 columns were taken before section 3's cut
after a new row, and with a join up to 85%; nothing in them but the updates depends on either.

| | 100,000: today | chunks | 1,000,000: today | chunks |
| --- | ---: | ---: | ---: | ---: |
| Full scan, second time | 36.9, 37.6 ms | 34.9, 35.5 | 627, 632 ms | 593, 594 |
| A row by id | 14.5, 14.4 µs | 2.2, 2.2 | 411, 413 µs | 110, 114 |
| Index search and its row | 25.3, 25.3 µs | 12.4, 12.4 | 820, 836 µs | 271, 272 |
| Commit of one insert | 901, 886 µs | 908, 866 | 1,153, 1,138 µs | 1,086, 1,112 |
| Commit of one update | 907, 871 µs | 819, 813 | 1,508, 1,544 µs | 1,038, 1,024 |
| Commit merged off the head | 1,522, 1,519 µs | 1,384, 1,349 | 2,244, 2,245 µs | 1,482, 1,527 |
| One row in 20 updated, the edits (at 1,000,000 as the 100,000 columns) | 118 to 137 ms | 36 to 44 | 7.0 to 7.6 s | 1.5 to 2.1 |
| Load, with its commit | 0.23, 0.23 s | 0.23, 0.24 | 2.23, 2.24 s | 2.33, 2.29 |
| `drop_table`, before its commit | 0.1 ms | 3 | 0.3 ms | 42, 44 |

**Its tests**, in a debug build: with chunks of 4,096 bytes, 448 of 450 of `btree`, `engine` and `model`, and all 68 of
`sqltest`, the script files among them. With chunks of 64 bytes, 180 of 183 of `tables`, 724 of 725 of the rest of `sql`,
the 21 oracles and the 68 of `sqltest`. Every failure is one of the four section 7 names. Some that pass say less than
they did, for the reason given there under `rows_key`.

## 9. Build order

Each step ends with `cargo test`, `cargo clippy --all-targets -- -D warnings`, `cargo fmt --check`, the files converted
back to CRLF, and a report. No step makes a commit.

1. **The gate first.** Section 8's table and section 5's workloads on the laptop server, the prototype against today's
   tree, taking turns, at 100,000, 1,000,000 and 3,000,000 rows, the scans after change taken once the blocks are sealed.
   Nothing in the tree is touched.
   - *Gate, yours:* whether to go on, by assumption 11's measures, with an index search and its row reported beside them:

     | Measure | Bar | A miss |
     | --- | --- | --- |
     | A fresh full scan | Within 5% of today's | Stop |
     | A row by id, at 1,000,000 rows | At least twice as fast | Stop |
     | A scan after updates, after turnover, and after four clients' inserts | Within 25% each | Stop |
     | A scan after four of five rows deleted | Within 25% | Step 6 is built; the plan goes on |

2. **The tree's two reads** (section 2), with their tests, and `engine`'s and `Merge`'s calls over them. Worth having
   alone.
3. **The rows in chunks** (sections 1, 3 and 4): the store, loading, coverage, the merge, and `CHUNK_MAX` for the tests.
   `server/` built and its tests run.
4. **Fullness and the deliberate breaks** (section 7).
5. **The planner's prices**: the parts of `tests/costs.rs` behind section 6's table, on the laptop server.
   - *Gate, yours:* the new prices, and with them the plans that move.
6. **`repack`** (section 5).
   - Built if step 1's scan after four of five rows deleted misses its bar.
   - *Gate, yours, otherwise, before it is built:* whether step 1's workloads show it is needed.
7. **Documentation**: `docs/client/tables.md` (what a read and a drop cost, `repack`), `docs/client/sql.md` (the lines
   that speak of the rows record, and the prices), `introduction.md` (`record_from` and `next_record`, since `Snapshot`
   and `Record` are public); `.claude/rules/btree.md`, `engine.md`, `model.md`, `tables.md` and `sql.md`; `AGENTS.md`;
   and `docs/remaining_work.md`, the walk of section 2 closed and section 10 entered.

## 10. Later

- **Indexes in chunks.** They are searched by the same halving. But counts and `index_at` need positions across records,
  which the tree knows and does not give; and many rows of one value would share one key.
- **A public collection over a range of keys**, a sorted map in chunks. This plan keeps the code in `store.rs`, for rows
  alone.
- **Entries without the escape**: a chunk is read whole, so an entry could carry its length and drop its `0xFF`.
- **A range of keys removed in one edit**, for `drop_table`.
- **The merge taking a table by its chunks**: rows changed in chunks the head left alone need no replay, but the indexes
  do.
- **`View::get` in one walk**, not three: found on the way, and apart from this.

## 11. What I checked

- **Read**: `cursor.rs`, `locate.rs`, `store.rs`, `tables/merge.rs` and `model/merge.rs`; in `handle.rs`, coverage,
  loading and dropping; every use of `rows_key`.
- **Not checked**: anything on the laptop server, or in the default shape; `partition`, `cluster` and `server/`'s tests
  on the prototype; clippy on it; `repack`, which is reasoned from the merge's code; a table read while its blocks are
  still open, where a scan after the four clients' inserts took 235 ms and today's 221, which I did not look into.
- **The prototype** is in `scratch/chunked-rows/proto`, a temporary folder that git ignores, with today's tree beside it in
  `base`, each with the measurements as `examples/bench.rs` and `examples/churn.rs`. If it is gone at step 1, steps
  2 and 3 are built first and step 1's gate follows them, before step 4.

## Assumptions

**Confirmed by you** on 22 December 2026, 1 to 10 as written, 11 with your change. Each with its other choice:

1. **Rows alone, not indexes.** *Other choice:* both together, which needs positions across records first.
2. **The one layout is replaced**, with no reader for the old and no second `Layout`. *Other choice:* a layout beside
   `Rows`, chosen for each table, which keeps today's for tables that are only scanned; none measured is better off with
   it.
3. **`CHUNK_MAX` is a constant of 4,096 bytes.** *Other choice:* the partition's leaf cap, which the merge would have to
   be given too. With other caps a chunk is several leaves, or part of one: right, and less good.
4. **The fence is the highest id a chunk may hold.** *Other choice:* the lowest, which needs a search for the record
   before a key.
5. **Section 3's cuts.** *Other choice:* always the middle, 61% full where 84% was, for four clients.
6. **Joined below half, with the next chunk alone, where the two fit.** *Other choices:* both neighbours, for 1 to 2%; or
   a margin left free, which kept 65% where this keeps 70%, and moves rows less often. I did not measure how often.
7. **The code stays in `store.rs`.** *Other choice:* a collection class first, with rows its first user. It would break
   that library's rule of one record a collection, which you decided.
8. **`drop_table` left as slow as section 4 gives.** *Other choice:* the range removal in this plan.
9. **`repack` last, and only if step 1 shows the need.** *Other choices:* built whatever, or left for later.
10. **The prices are measured again in this plan.** *Other choice:* left as they are, which keeps every plan and leaves
    some of the gain unused.
11. **The gate's measures** in step 1: 5% on a fresh scan, 25% on one after change, and twice as fast by id. **Changed by
    you**: a miss after four of five rows deleted calls for `repack` (step 6) and does not stop the plan. Fullness alone
    puts that scan at 81 / 66, 1.23 times today's, at the edge of the bar. As I wrote it, any miss stopped the plan.

## Implementation notes

**Step 1: the gate's measurements** (22 December 2026), the prototype against today's tree on the laptop server, in the
single shape. No source in the tree was changed, so the tests, clippy and fmt were not run. *Gate:* to go on (your decision, 22 December 2026).

| Measure, at 1,000,000 rows | Bar | Today | Chunks | Chunks against today |
| --- | --- | ---: | ---: | --- |
| A fresh full scan | Within 5% | 934, 919 ms | 880, 940 | 2% faster |
| The same, blocks sealed | | 933, 915 ms | 933, 938 | 1% slower |
| A row by id | Twice as fast | 696, 619 µs | 182, 181 | 3.6 times as fast |
| A scan after updates | Within 25% | 2,617 ms | 2,377 | 9% faster |
| A scan after turnover | Within 25% | 2,002 ms | 1,893 | 5% faster |
| A scan after four clients' inserts | Within 25% | 2,810 ms | 2,661 | 5% faster |
| A scan after four of five rows deleted | Within 25% | 328 ms | 324 | 1% faster |
| *Beside them:* an index search and its row | | 1,067, 1,241 µs | 449, 334 | 2.9 times as fast |

The other sizes, the scans after change from sealed blocks:

| | 100,000: today | chunks | 3,000,000: today | chunks |
| --- | ---: | ---: | ---: | ---: |
| A fresh full scan | 55.3, 55.7 ms | 53.7, 53.8 | 2,802, 2,754 ms | 2,816, 2,801 |
| A row by id, sealed | 25.7, 25.9 µs | 3.7, 3.7 | 1,045, 1,037 µs | 189, 142 |
| An index search and its row, sealed | 46.8, 46.2 µs | 23.7, 24.0 | 2,007, 1,895 µs | 811, 922 |
| A scan after section 5's updates | 240, 267 ms | 182, 190 | not run | |
| After turnover | 155, 144 ms | 188, 161 | not run | |
| After four clients' inserts | 260, 256 ms | 289, 276 | not run | |
| After four of five rows deleted | 12.3, 11.3 ms | 10.9, 10.7 | not run | |
| After section 8's updates, 15 in 100 rows | 59.0, 55.9 ms | 54.5, 54.4 | 8.3 to 8.9, 8.2 to 9.7 s | 4.6 to 5.0, 4.1 to 4.2 |

What else moved:

| | Today | Chunks |
| --- | ---: | ---: |
| Commit of one update, 1,000,000 rows | 13.3, 9.5 ms | 7.1, 6.6 |
| Commit merged off the head, 1,000,000 | 14.2, 14.2 ms | 10.2, 9.8 |
| One row in 20 updated, the edits, 1,000,000 | 10.2 to 14.7 s | 2.6 to 4.2 |
| The same, 3,000,000 | 166 to 312 s | 27 to 37 |
| A scan after section 8's updates, 1,000,000 | 1,030, 1,032 ms | 1,114, 1,116: 8% slower |
| Section 5's workloads, 1,000,000: updates, turnover, clients, deletes | 65, 175, 22, 45 min | 12, 76, 18, 16 |
| `drop_table`, before its commit, 1,000,000 and 3,000,000 | under 1 ms | 82 and 275 |

- **The runs.** 100,000 and the benchmark of section 8 at every size twice, the two trees taking turns; section 5's
  workloads at 1,000,000 once, and at 3,000,000 not at all, both at your word. So nothing repeats the four scans after
  change of the first table.
- **Which scan of several**: the first table's fresh scan is each run's second, as in section 8, and the sealed one below
  it the median of three; section 5's workloads give the best of five; the scan after section 8's updates is a median of
  three, at 100,000 rows the last.
- **The fresh scan was run again**, since its sealed runs at 1,000,000 rows spread by more than the bar (875 to 974 ms
  today, 926 to 942 with chunks). Four more loads of each tree, eleven scans after the first of each: the medians are 898
  to 947 ms today and 870 to 877 with chunks, and from sealed blocks 906 to 960 and 869 to 898, so 5% faster in both.
- **Sealed.** Each system was stopped after its changes, started with a short `max_open_age` until no open block was
  left, and started again as it was. The benchmarks gained this, and a fingerprint of every row's id and values, which was
  the same for both trees in every pair but one: there today's tree had 26 inserts for 150, in a test that is timed, while
  the server's disk was in a slow spell. That run's commits (157 ms) are left out.
- **Before the seal** one scan is over 25%: turnover at 100,000 rows, 77 ms against 59 (30%). At 1,000,000 it is 2,074
  against 2,189. The most over after the seal is the same workload at 100,000, 17%.
- **Fullness** is section 5's at 100,000 rows and the same at 1,000,000: 58% after updates, 70% after turnover, 84% after
  the clients, 66% after the deletes.
- **`repack`**: the scan after four of five rows deleted meets its bar at both sizes, so step 6 is not called for by it
  and has its own gate.
- **Where the prototype is not section 3**: a chunk's last row that grows is cut before, not past the middle. Step 3
  does as section 3 says.
- **The disk**: a probe of 500 synced writes took 0.6 to 0.9 s between most runs, but 2.0 s after the updates on today's
  tree, 3.9 and 4.5 s after the two turnovers, whose 18 to 20 GB had just been removed, and 8.4 s after the run left out.
- **Not looked into**: why today's tree takes three times a fresh scan after the updates at 3,000,000 rows; and why, at
  100,000 rows, a scan after turnover is two to three times as long from sealed blocks as before the seal, on both trees,
  and one after updates over three times with chunks. At 1,000,000 rows neither is. So the smaller size's figures after
  change say more about reads of sealed blocks than about the rows' layout.

**Step 2: the tree's two reads** (22 December 2026), section 2, with the calls over them in `engine`, `Merge` and the
models' handles. Nothing uses them yet.

- **`cursor_from` and `next_record`** as planned. A cursor changes its record only once every read of a move has
  succeeded, so one that fails stays where it was, and so does one at the last record. From a missing record, or one
  removed under it, it goes on to the first key above.
- **`Record::next_record` ends where the handle's keys do**: a `Record` carries the highest key it goes on to, which
  `named` sets on every one it gives, those of `record` too.
- **`changed_records_at` takes a `RangeInclusive`**, as `rows_keys` will be. A departure from the prototype: what is left
  of a record already listed is dropped as it comes up, where the prototype read on to the record's end at once, so asking
  for one reads no further than the first difference.
- **A shared subtree can be read after all**: a record that only one version has puts the two walks out of step for a
  few branches. `changed::a_record_come_or_gone_reads_little_and_the_first_of_many_less` holds it to 8 more than the
  branches that differ, in a tree of 200 records.
- **Tests**: the new `btree/tests/changed.rs`, against the dumped versions; seven more in `btree/tests/cursor.rs`; the walk
  through every record in each check of the model test, and a cursor there that goes on by a record a step; and one or
  more for `engine`, `named`, `tables` and `Merge`.
- **Deliberate breaks**: sixteen, section 7's two for this step among them (`next_record` leaving the old key; a subtree
  passed over when only its size is the same). Thirteen failed a named test. With a record already listed dropped on one
  side alone the walk never ended, and its list grew until the test was stopped by hand. Reading the shorter of two
  subtrees first failed nothing: `changed::versions_of_different_heights_share_what_they_have_in_common` was written
  for it, and fails with it. The last, a queue not emptied past the range, showed that the line did nothing, and the line
  is gone.
- **The guide and the rules** are brought up to these calls here and not at step 7, as `AGENTS.md` asks of a public call:
  `introduction.md`, whose claims were run on a local system, `merge-functions.md`, and `btree.md`, `engine.md` and
  `model.md`.

**Step 3: the rows in chunks** (23 December 2026), sections 1, 3 and 4. A directory written before it is not read.

- **`store.rs`**: as section 3 says. A write works out the chunk's new bytes first. If they fit it makes one edit, or a
  delete and an insert, in the record; if not, each part is written whole. A removal that joins writes its rows into the
  next chunk, and not first into its own.
- **`load_table`** cuts through the same file's `Chunks`.
- **The errors**: a chunk that does not read is `Malformed` at its own key, where an entry shorter than a row id was
  `Stored` before. SQL's error of an index that names a missing row has the key of the chunk that would hold it, asked of
  the table (`Table::chunk_of`), so the layer no longer makes a key itself. In one place no id is known, a grouping whose
  index loses an entry between two reads of it, and there the first chunk's key stands.
- **The limit in the tests**, a departure from section 7: not lowered by the shared setup but where `Db` and `Tables`
  begin, as `MAX_INDEXED` is, since over thirty tests make their own. So no test of the crate runs at 4,096 unnoticed.
  `tests/costs.rs`, the fullness tests and a third run of the faults model, added for it, ask for 4,096.
- **Tests changed**: those that named `rows_key`, written again over every chunk. `rows_merge`'s two paths may cut
  differently, so it compares the rows' bytes joined together. The four that section 7 expected to change did, and no
  other test failed at 64 bytes.
- **Tests new**: `chunks` (the store, loading and the limits) and `chunk_merge` (section 7's merges).
- **`server/`**: built, and its tests pass. **The rules and `sql.md`** no longer speak of one rows record.

**Step 4: fullness and the deliberate breaks** (23 December 2026).

- **Fullness**, in `fullness`: section 5's workloads over 10,000 rows, in one transaction of the store alone:

  | | Full | Held to |
  | --- | ---: | ---: |
  | Inserted in order | 98% | 98% |
  | Every row updated about once | 57% | 55% |
  | Turnover | 70% | 67% |
  | Four of five rows deleted | 70% | 63% |
  | Four clients in turn | 86% | 80% |

- **Deliberate breaks**: twenty-nine, with the seven of section 7 that were left. Twenty-eight failed a named test. A chunk
  joined at half, not only below it, failed nothing;
  `chunks::a_removal_joins_a_short_chunk_with_the_next` now has that case, and fails with it. With the drop's question
  asked of the last chunk alone, only the new `chunk_merge` test failed.

**Step 5: the planner's prices, measured** (23 December 2026), on the laptop server. *Gate:* the recommended prices, and
`MET_SHARE` a half (your decision, 23 December 2026).

*Measured* with part five of `tests/costs.rs`, in rows walked:

| Rows | A row by id where reading by id and one walk cost the same | A row at random | A probe | `PROBE` today |
| --- | ---: | ---: | ---: | ---: |
| 1,000 | | 6 to 8 | 9 | 28 |
| 3,000 | | 7 to 10 | 11 | 40 |
| 10,000 | | 9 to 14 | 15 | 50 |
| 30,000 | | 7 to 20 | 12 | 70 |
| 100,000 | 9 | 12 | 18 to 20 | 115 |
| 300,000 | 11 | 14 | 26 to 83 | 140 |
| 1,000,000 | 10 to 11 | 126 to 159 | 180 to 250 | 800 |
| 3,000,000 | 11 to 12 | 185 to 228 | 250 to 375 | 1,700 |

- **`BY_LENGTH`** is 64, 64, 90 and 107 at the last four sizes. Today's tree, run beside this one, crossed at 1 in 58 at
  100,000 rows as before. 300,000 and 3,000,000 rows have no such control.
- **One price does not fit from 1,000,000 rows.** Ids that lie far apart miss the block cache nearly each time: 1 in 64
  cost 24 to 34 a row, 1 in 512 153 to 208, and ids in an index's order 224 to 321. Up to 300,000 rows a row costs 10 to
  12 however far apart the ids lie.
- **`SEARCH_BY_LENGTH`** stands: 100 to 165 at 1,000,000 rows against its 130.

*Tried* with part six (one table, joins, ordered reads), 41 queries at 100,000 and 1,000,000 rows, each set in a copy of
the tree. All have `WALK_FACTOR` and `BY_LENGTH` at 10 up to 300,000 rows, and `PROBE` at 9, 11, 12, 13, 19, 30, 200 and
400. Milliseconds; the queries that a set moved by more than 0.2 ms and a quarter:

| 1,000,000 rows | Today's prices | 11 | 90 | 25 | 25, `MET_SHARE` a half |
| --- | ---: | ---: | ---: | ---: | ---: |
| `ORDER BY w LIMIT 1250`, `w` as the ids go | 723 | 61 | 712 | 735 | 704 |
| `ORDER BY r LIMIT 1250`, `r` shuffled | 709 | 2,081 | 705 | 700 | 703 |
| 1a: `p = 3 AND q = 7` | 3.8 | 148 | 3.8 | 176 | 3.8 |
| 1c: `p IN (1, 2, 3) AND q < 100` | 665 | 374 | 627 | 368 | 363 |
| 4d, 1,000 rows: `p = 3 AND s = '...'` | 0.60 | 0.35 | 0.34 | 0.33 | 0.33 |
| 5c: a join, one table filtered by `IN (SELECT ...)` | 1,555 | 1,206 | 1,569 | 1,205 | 1,201 |
| 7e: a join on a skewed column | 1,020 | 215 | 1,026 | 213 | 222 |

| 100,000 rows, the same price in every set | Today's prices | `MET_SHARE` a quarter | A half |
| --- | ---: | ---: | ---: |
| `ORDER BY w LIMIT 125`; `r`, shuffled, the same | 49 | 5.0 to 5.4 | 5.2 to 5.5 |
| 1b: `p IN (1, 2, 3) AND q < 10` | 3.3 | 4.5 to 4.8 | 3.3 |
| 1c | 45 | 15 to 16 | 16 |
| 4d, 1,000 rows | 0.61 | 0.30 to 0.31 | 0.31 |
| 5c | 108 | 80 | 80 |

- **Slower in the last set**: 4e on 1,000 rows (0.16 to 0.19 ms before, 0.28 to 0.31 now), and at 1,000,000 rows 7g (0.25
  and 0.29).
- **The two ordered reads** at 1,000,000 rows have the same estimate, so a price that takes one takes both: about 20 or
  less. Telling them apart needs to know how an index's order follows the ids', which nothing keeps.
- **`MET_SHARE`**: an `AND` adds an index only where its part costs at most a quarter of the best read of one, and that
  read is now priced low, too low where its ids lie far apart. So 1a, whose 1,000 rows cost about 200 each, lost its second
  index at 1,000,000 rows, and 1b at 100,000. A half gives both back, 1a narrowly: its part costs 10,130 against a limit of
  12,565, so a second index a quarter less selective would still be left out. The quarter was never measured
  (`docs/sql-new-reads-plan.md`, section 11), and it is not one of section 6's three prices.
- **The plans that move** in the last set, of the 41:

  | Query | Rows | Was | Is |
  | --- | --- | --- | --- |
  | `ORDER BY w` or `r`, `LIMIT 125` | 100,000 | `spread`'s index, sorted | The order's index, giving up onto that |
  | 1c | Both sizes | A scan, in effect | Two indexes |
  | 7e | 1,000,000 | A scan of `orders`, `kinds` held | `orders` looked up for each of `kinds` |
  | 5a | 100,000 | `c` through its subquery, `e` looked up | `e` scanned, `c` held; as long |
  | 1a | 100,000 | Two indexes | One; 1.13 times the fastest |
  | 4c on 100, 300 and 3,000 rows, 4d on 3,000 | | Two indexes | One; as fast or faster |
  | 4d on 1,000 rows | | `p`'s index | `s`'s |

  5c has the same plan and reads by id where it walked.
- **What 25 risks**: a read in an index's order whose estimate is wrong may read more rows by id before it gives up, up to
  40,000 at 1,000,000 rows against 11,111. With section 6 of the heuristics plan off, so that nothing stops it sooner, the
  shuffled `LIMIT 10` that keeps nothing until its far end took about 9.6 million rows walked, against 3.2 million at 90.
  With it on, as built, it took 0.97 million and 0.93.
- **Recommended**: `BY_LENGTH` 10, 25 and 30 at 300,000, 1,000,000 and 3,000,000 rows, `WALK_FACTOR` 10, `PROBE` as tried but
  300 at 3,000,000 and 40 at 300,000 (its two indexes there gave 26 and 83), and `MET_SHARE` a half.
- **Not run**: part six at 3,000,000 rows, so nothing tried its prices of 30 and 300, nor the 40; and parts seven and eight, whose
  constants (`HOP_SEARCH`, `BATCH_ROWS`, `OUT_OF_ORDER` and others) were set on the old layout.
- **Tests**, with the recommended prices in a copy of the tree: 53 of the SQL tests and `sqltest::explain` fail. Each stops
  at a price, a plan or a count of rows read that it pins, and none at a result; but each stops at its first, so what comes
  after it was not checked. Of the 21 oracle tests 20 pass, and the other stops at a plan. They were written again
  once the prices were set, below.
- **With the length pricing off**, which only a test can ask for, a read in an index's order now goes on until a tenth of
  the table is read by id: 20 to 26 million rows walked for the shuffled far end against 4 million.

*Set*, after the gate:

- **The prices**: `WALK_FACTOR` 10, `BY_LENGTH` 10, 25 and 30, `PROBE` 9, 11, 12, 13, 19, 40, 200 and 300, and `MET_SHARE`
  0.5. `SEARCH_BY_LENGTH` is not touched.
- **The tests that failed were written again**, and each now runs to its end: none failed at a row. Where the new prices
  took from a test the plan it is about, its data or its `LIMIT` was changed so that it still meets it: the ordered reads'
  margin, a grouping on a guess, an index met past its share, two script tests of several indexes and of an aggregate made
  a join.
- **Plans that moved in them**, and stand: loops read in their keys' order are now taken where a held and keyed table was
  (four tests of `in_order`); a grouping under `nocase` with a `LIMIT` reads its index in order (`explain/groups`); and an
  `EXISTS` an index answers is run for each of 100 rows, and made a set for 1,000 (`widened`).
- **Deliberate breaks**: each price moved on its own, and `WALK_FACTOR`: a named test failed for each point of `BY_LENGTH` and for
  the first of `PROBE`. Its other seven points failed nothing, and nor did `MET_SHARE` put back to a quarter, so
  `searches::a_search_and_a_count_by_hand` now has every point of it and of `SEARCH_BY_LENGTH`, and
  `new_reads::several_indexes_weighed` an index whose part lies between a quarter and a half. Each of them fails now.

**Step 6: `repack`** is not built. *Gate:* left out (your decision, 23 December 2026), since the scan after four of five rows
deleted met its bar. It is in `docs/remaining_work.md`, section 5.

**Step 7: the documentation** (23 December 2026): `docs/client/sql.md` (the prices, what follows from them and the
`EXPLAIN ESTIMATE` example; its four snippets that hold a plan were run again and pass), and
`docs/client/tables.md`, whose costs were measured again on the laptop server with the load tool's `tables` (four runs),
`index-build` and `tables-writers` (one each); the rules `sql.md`,
`sqltest.md` and `client-guide.md`, those of steps 2 and 3 being done with them; `AGENTS.md`; and `docs/remaining_work.md`,
which has section 10 and what the prices leave. Found on the way: the guide still gave the rule of the set as
`n * 100 < length`, which the heuristics plan had replaced by the price of a search.

### A review after the build (23 December 2026)

A review of every step found no row lost, held twice, misplaced or wrongly merged, and eight smaller things, each checked
against the code before it was fixed:

- **The faults model could not see a row held by two chunks**: it compared the scan as a map, and never called
  `check_chunks`. It compares a list now and calls it, and two more runs have the clients and the merge cut at different
  limits.
- **No test of its own held the bound of `joined`**, which keeps a short chunk from being joined into the index's record
  after it once the last chunk has gone: `chunks::a_join_stays_among_the_rows`.
- **The key of the error of a missing row** was tested in no join and no grouping by hops. And in three places of
  `exec/group.rs`, not the one step 3's note gives, the row is there and it is the index that lacks its entry: they give an
  error of their own now, `exec::no_entry`, at that row's chunk. `sql/tests/damaged.rs` tests both.
- **Five comments** still had what the old prices gave: `BATCH_ROWS`, `index/order.sqltest`, `select/group-by.sqltest`,
  `sub_joins::weighed_by_the_estimate` and `correlated.rs`.
- **`Record::next_record`'s rustdoc** said that a model's handle may leave out keys it reserves, which only a model of this
  crate can do (`Record::ending_at` is `pub(crate)`). It says so now; the call is not made public.

Found on the way: the rule `sql.md` still had the SQL layer make a row's key itself, and `docs/remaining_work.md` had
`BATCH_IDS` above a walk's crossing, which the new prices moved past it.

**Deliberate breaks**: the bound of `joined` taken out, the id replaced by 0 at each of the two sites in joins and the three
in groupings, and a join of chunks that leaves the shorter in place. A named test fails for each; the last failed at the
list of rows, and `check_chunks` fails there when given the lower of the two limits.
