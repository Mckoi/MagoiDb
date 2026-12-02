# New reads: design plan

Stage 8 of the order in `docs/remaining_work.md`, section 8, the last of its stages: the
reads `db::sql` does not have. Each is one more way to read a table, a join's step or an
aggregate, for the chooser to weigh by stage 5's numbers. The stage names eight groups of
points; this plan takes them as eleven reads, in four parts, each read behind a switch of
its own and droppable alone.

```text
SELECT u.name, p.v FROM users u JOIN plain p ON p.k = u.age
  users: 10,000 rows; plain: 10,000 rows, no index on k

today                                       with this plan
join                                        join
  scan users AS u                             scan users AS u
  hold plain AS p                             hold plain AS p
    joining: p.k = u.age                        keyed by: p.k = u.age

every row of plain tried against every      plain's rows sorted once by k, and each row
row of users: 10^8 tries, some 30,000,000   of users a search of memory: some 80,000
rows walked by the estimate                 rows walked by the estimate, by hand

  today's shape is as `EXPLAIN` printed it on a scratch database of 3 rows a table
  (section 23); the lengths and the numbers are by hand (a try 0.3, a held row 0.25, a
  comparison of a key 0.1 to start, 10 rows a value)
```

**Status:** written on 1 December 2026 against `58e428d`, and revised the same day after a
review against the source. **Built**, every step, by 2 December 2026, both gates decided (its
[Implementation notes](#implementation-notes)). All twenty-two [assumptions](#assumptions) are
settled as written (1 December 2026: 1, 2, 11 and 12 confirmed directly by the user; the
other eighteen settled as written at the user's request after the review). Section 23 says
what was read, what was run and what was not checked.

In short:

1. **What an index holds** (section 3). A slot of an index is a row id, or the first
   column's 8-byte prefix and a row id. So "a read of an index alone" is, as stored, a
   read of ids, of counts, and of the first column's value where its prefix is the whole
   value (INTEGER, REAL, BOOLEAN). The plan promises that and no more; an index that
   holds its columns' values is a stored format of `tables` and a plan of its own
   (assumption 2).
2. **Part one, joins** (sections 4 to 8): a held table keyed by the columns it is joined
   on, a set made first among them; a value known from the outer row as a lookup's value
   and as a key (an expression, a correlated scalar subquery, a `LIKE`'s stem); lookups
   kept by their values; and lookups a batch of outer rows at a time.
3. **Part two, aggregates** (sections 9 and 10): `count(*)` from an index's length or a
   count of its ranges, `min` and `max` from a range's two ends, an uncorrelated
   quantified comparison's edges the same way, and a grouping counted group by group by
   hops along an index.
4. **Part three, one table** (sections 11 and 12): several indexes read for one table,
   their ids met for an `AND` and joined for an `OR`; and an index read past a first
   column it has no condition on, one hop for each of that column's values.
5. **Part four, less of a row** (sections 13 and 14): two calls in `tables` (a row's
   chosen columns; an index's entries with the value their prefix holds), a read and a
   hold of only the columns a block names, and a read of an index alone where it has
   what the block names.
6. **Nine heuristics, eight new numbers** (section 19). Each number starts unmeasured;
   part eight of `tests/costs.rs` and two gates set them and decide what is on by
   default.
7. **What moves behind it** (section 15): stage 6's rule and stage 7's rule 14 were
   measured against a set tried row by row. Gate 1 runs their measurements again with
   the set keyed, and decides `docs/sql-rule14-items-plan.md` with them.

Sixteen build steps (section 21). A step that moves a plan the suite pins stops and
lists it.

Twelve things are easy to miss:

- **No index holds a value past its first column's prefix.** SQLite's `COVERING INDEX`
  (in its plan for eleven of the sixteen statements I ran, section 23) has no like here
  without a new stored format. What the slots do give is exact, and section 14 says where
  it is enough.
- **An index's entries cost nothing in the estimate today.** `choose::read_cost` is
  `search * ranges + min(by_id * rows, length)`: the slots a range reads are not priced.
  Every read of this plan that trades rows for slots needs a price for a slot (`SLOT`),
  and the reads it is weighed against need the same term, or the weighing is not even
  (section 2, assumption 6).
- **A held row tried is a row cloned.** `Loops::next_at` clones each held row into the
  joined row and then evaluates the conjuncts: a key spares the clone as well as the
  comparison, for every row it rules out.
- **A key must give its matches in held order.** The held rows are in row id order, and
  `join_oracle`'s reference and stage 7's "the loops give their rows in the first
  table's order" rest on it. The key is a list of places sorted by the key's values and
  then by place, so the matches of one outer row come as they do today.
- **Equal under `=` is one value only within a type and a collation.** A key, and a
  value an index alone gives through a point, are taken only where the comparison is
  `By::Index` in the column's own collation; an INTEGER compared with a REAL
  (`By::Numbers`) is neither.
- **`max` keeps the first of its ties.** `aggregate::State::take` takes a value only
  when it is greater, so the row a `max` shows is the tied row of the lowest id, and an
  index's last slot is the tied row of the highest. The read takes the first slot of the
  last run, one search more (section 9). SQLite 3.50.4 shows the other row once an
  index is there (section 16, assumption 12).
- **A lookup's or key's value that fails must fail as a filter does.** `u.id + 1` evaluated once
  an outer row fails for a row whose lookup or held table would have found nothing. The value is
  tried when the read or probe opens; where it fails, that template drops out of the walk (and no
  column after it leaves the filter), or a keyed probe tries every held row, its conjunct in
  the filter, so that the statement fails exactly where it does now (sections 4 and 5).
- **A lookup that turns into a scan scans for every outer row.** `Made::Scan` today (a
  set too large to read) walks the table once an outer row. With values that can have
  no stem or can fail it would be common, so a lookup's scan holds the table once and
  tries it (section 5).
- **A count is exact only where nothing is left to filter.** A `LIKE`'s stem gives a
  range and stays in the filter (`leaves: false`); a count of that range is not the
  count of the rows kept.
- **Sorted ids of several indexes may come twice.** `Loops::ids` and `exec::read_index`
  assert that no id comes twice, since one index's ranges never overlap. An `OR`'s arms
  do; the join of their ids drops the second.
- **A keyed hold is paid for at every run.** A correlated subquery's join holds its
  tables again at each run (`docs/remaining_work.md`, "a held table kept between runs"),
  so its key is made again too. The estimate prices the key in the part a run always
  pays (`Costed::whole`), and the held table kept between runs stays for later
  (section 22).
- **The suite's tables are short and every held equality gains a line.** Nearly every
  join pinned in `sqltests/explain/` holds a table on an equality: step 2 moves their
  text by the `keyed by` line, and their costs, and is the step with the longest list.

## 1. Terms

- **The joins plan**, **the counts plan**, **the statistics plan**, **the estimate
  plan**, **the heuristics plan**, **the subquery joins plan**, **the ordered-reads
  plan**: `docs/sql-joins-plan.md`, `docs/sql-counts-plan.md`,
  `docs/sql-statistics-plan.md`, `docs/sql-estimate-plan.md`,
  `docs/sql-heuristics-plan.md`, `docs/sql-subquery-joins-plan.md`,
  `docs/sql-ordered-reads-plan.md`.
- **A slot**, **an entry**: one row's place in an index; the entry is what a read of the
  index gives for it, its row id and, where the prefix is the whole value, its first
  column's value.
- **Named**: a column of a source is named by a block if any expression of the block
  reads it: an item, a conjunct, a key, a `HAVING`, a template, or a captured value of a
  subquery the block holds.
- **A hop**: one search of an index for the first slot past a value of its first
  columns.
- **A key** of a held table: the columns an equality joins it on, with the list of its
  rows' places in their order.
- **Rows walked**: the estimate's unit, a row read by a walk of the rows record.
- **To start**: a number's first value, by hand, not measured; its row of the
  measurement and its gate set it.

## 2. What changes, and what does not

**Changes.** The plan gains reads: `Reading::Held`'s key, `Reading::Lookup`'s kept
rows and batch, three forms of a template's value, `Access::Merged`,
`Access::Skipped`, an access read alone, and a grouping answered from an index.
`choose::Problem::step`, `conditions::by_cost` and `numbers::pick` weigh them.
`tables::Tx` and `tables::View` gain two reads. The estimate gains three prices.
`EXPLAIN` gains a line for each.

**Does not change.** What a statement gives (section 16, with its two exceptions, each
already true of stage 7's reads). The row codec, an index's slots, the merge: nothing
stored changes. The rule of the pick on a table that is not counted or analysed, but
where a section says so. The reference (`Reads::Held`): every table scanned, held and
tried row by row, no key.

**The prices.** Three, in `plan/choose.rs`, each a starting value:

| Price | To start | What it is |
| --- | --- | --- |
| `SLOT` | 0.1 | One entry of an index read in a range, in rows walked |
| `KEY` | 0.1 | One comparison of a search of a held table's key |
| `KEPT` | 0.5 | One lookup answered from the rows kept for its values |

`read_cost` gains `SLOT * rows` for an index's ranges, under the switch, so that a read
of more slots and fewer rows is weighed against one index on equal terms (assumption
6). It is small beside a row by id (64 to 107) and moves an estimate's number by a
fraction of a percent; step 1 lists every plan it moves, and stops if one is not a tie
broken.

## 3. What an index holds

`tables/index.rs`: a slot is the row id, or `[prefix: 8 bytes][row id]`, the prefix of
the index's first column: for INTEGER, REAL and BOOLEAN the whole value, for TEXT and
BLOB the first bytes, all zeros for NULL (and for the lowest INTEGER, and one REAL). An
index made through SQL has a prefix where its first column is INTEGER, REAL or BOOLEAN,
and none on TEXT (the dialect has no syntax for it).

So, with no row read, an index gives:

- **How many rows** it holds (`index_len`) and how many a range holds (`index_count`,
  two searches).
- **The ids** of a range, in its order or backwards.
- **Whether a range holds any row.**
- **The first column's value** of each slot of a prefixed index on INTEGER, REAL or
  BOOLEAN: for BOOLEAN, all zeros is always NULL (no row read); for INTEGER (`i64::MIN`)
  and REAL (one negative NaN), a slot whose prefix is all zeros reads its row.
- **A column's value where the read's points fix it**: under `user_id = 7` every row of
  the range holds 7 in `user_id`. True where equal is the same value: INTEGER, BOOLEAN,
  BLOB, REAL (an index compares by `total_cmp`, so `0.0` and `-0.0` are two values) and
  TEXT in `binary`; not TEXT in another collation.

It does not give a second column's value, a TEXT value, or a row's large values. A
query that names those reads the row.

**What this leaves of the stage's words.** "A read of an index alone where it holds
every column a query names" is section 14, by the list above. "A held table of only the
columns a query names" is section 13, from the rows, not from an index. "What makes an
index's order pay without a `LIMIT`" holds for the queries section 14 takes and not for
the rest: `ORDER BY age` naming `name` still reads each row by id, and sorts. "A join
through the order of two indexes" is not taken (section 22 gives its arithmetic).

## 4. A held table keyed

**Today.** A later table of a join with no index for its joining conjunct is held
(`exec/join.rs`, `Loops::hold`: its rows its own filter keeps, a `Vec` in row id order)
and every held row is tried against every outer row (`next_at`: the row cloned, then
`keeps`). A set made first by the subquery joins plan is a `Source::Derived` read the
same way, and no lookup is ever made on one. The estimate has it: `TRY * held_rows *
outer`.

**The read.** `Reading::Held` gains `keyed: Option<Box<Keyed>>`:

- `columns`: the held source's columns of the key, in the order of its conjuncts.
- `values`: for each, the other side of its equality, an expression over the tables
  before (section 5's values: an outer column, a constant, a captured value, an
  expression, a scalar subquery).
- `by`: each pair's `By`.

A conjunct `c = v` of the step's kept `joining` conjuncts (not an `implied` duplicate) is a
key's where `c` is a bare column of the
held source, `v` reads only the tables before it and what a template's value may read,
and the comparison is `By::Index` in one type (TEXT in any collation the handle has:
the key compares by the comparison's `By`, not the column's). Every such conjunct of
the step is in the key. The conjuncts stay in `joining`: a match is tried as today, so
the key need only never lose a row.

**The executor.** `Held::Rows` gains the key, made at the first probe: the places of
the held rows whose key has no NULL, sorted by `Collations::compare` on the key's
columns and then by place. A probe evaluates `values` for the outer row (a NULL, or a
value that does not cut to the column: no match; if evaluating a value of section 5 fails,
the probe falls back for that outer row to trying every held row `0..rows.len()` in order,
so `joining` fails only if a row reaches it, as today), finds the run of equal keys by a
binary search, and `Cursor::Held` walks that run's places in place of every row. The
run is in held order, so the joined rows come as they do today. A group's rows with no
match are NULLs as today: the key changes which rows are tried, not what a match is.

**Its bytes.** The key is 8 bytes a held row, counted against `Loops::left` with the
rows; a table whose rows fit and whose key does not is held and not keyed.

**What it costs.** In `Problem::step`, where a key's conjunct is at the table:

```text
held, keyed = read_once + filtering + HOLD * held_rows          (as today)
            + KEY * held_rows * log2(max(held_rows, 1))         (the key, once: in `whole`)
            + outer * (KEY * log2(max(held_rows, 1)) + TRY * matched)
            + joined                                            (on matched * outer rows)
matched     = held_rows * the weight of the key's conjuncts
```

A table read again past `HOLD_BYTES` has no key. The lookup is still taken where it
costs no more (`cost <= held`): with a key that bar is far lower, so a lookup gives way
to a keyed hold once the outer rows would read more than a share of the table, about 1
in 46 of it at 100,000 rows by hand (a lookup of one row 139, a search 75 and a row by
id 64; the table held and keyed some 295,000, and 2 an outer row). That is the stage's "the same map could take the
place of lookups", by the estimate and with no rule of its own.

**A set.** A set made first is held as any source, so it is keyed by its correlating
equalities with nothing more written. `sub::rule_takes` and its bounds were measured
against a set tried row by row: section 15.

**Not keyed:** a bound (`a.x < b.y`), which would give its matches in the key's order
and not the held order (assumption 8); a conjunct with `waits` (an outer join made inner,
whose `ON` conjuncts run before it); the first table; a table under `Reads::Held`.

## 5. A value known from the outer row

**Today.** `index::operand` takes four values for a lookup or a made read: a constant, a
bare column of another source, a captured value, an uncorrelated scalar subquery. `b.k
= (SELECT max(k) FROM c WHERE c.a = a.id)`, `o.user_id = u.id + 1` and `o.note LIKE
u.name` are filters of a held table (section 23's plans).

**Three more.** `Operand::Made(Box<Bound>)`: any expression that reads only columns of
the tables before the step, captured values and constants, of the column's type, in a
comparison `in_order` for the column:

- **An expression over outer columns.**
- **A correlated scalar subquery** whose captured values are columns of the tables
  before. It is run by the `Runner` for the outer row, its answer kept by its captured
  values as any correlated subquery's is, so that a thousand outer rows of one value
  run it once.
- **A `LIKE` whose pattern is such an expression**, its escape a constant:
  `Form::Stem`, the range from the pattern's stem to the stem's end
  (`Collations::stem_end`), made for each outer row by the function a constant
  pattern's range is made by. The `LIKE` stays in the filter.

They are values of a key (section 4) too.

**A value that fails, or gives no range.** A value is evaluated when the read opens for
an outer row.

- Where `Bound::fails` says it cannot fail, it is a value like any other, and its
  conjunct leaves the filter where an outer column's would.
- Where it can fail, its conjunct stays in the filter (`leaves: false`). In `index::shape`,
  a point template leaves the filter only where `t.leaves`, and no column after a point
  template that can fail leaves the filter (so dropping it at runtime never loses a later
  column's conjunct). If it fails for an outer row, that template yields `Instance::Always`
  (leaving earlier columns' ranges intact, and falling back to the scan below only if
  nothing before it remained), and the conjunct fails in the filter if a row reaches it
  and not otherwise: the statement fails exactly where it fails today.
- For `Form::Stem`, a NULL pattern (with a constant escape) gives `Instance::Never`
  (`Made::Nothing`), since `LIKE NULL` is never TRUE; a pattern with no stem, or a
  pattern/escape that fails to parse, yields `Instance::Always` (falling back to earlier
  columns' ranges or the scan below).

**A lookup's scan holds the table.** Where a lookup's ranges come to `Made::Scan`, the
step holds its table once (`Loops::hold`, by a scan, its own filter applied, within
`Loops::left`) and that outer row tries the held rows; every later scan of the step
reads the same held rows. Past the budget it walks, as today. This changes today's
`Made::Scan` (a set too large to read as points) the same way.

**Never a scan** (the ordered-reads plan, section 7): a chain's link and a join's read
in order take only templates that never drop out. A value that can fail, and a stem,
can; neither is such a template.

**What it costs.** As an outer column's value: the share of an equality, a range's
quarter, a stem's sixteenth; a correlated scalar subquery's run for each outer row
besides (`estimate::subquery_costs`, which prices it today as a conjunct's run for each
row that reaches it: with the lookup it is once an outer row, with the filter once a
pair tried).

## 6. Lookups kept by their values

**Today.** Each outer row searches the index and reads its rows by id, though a
thousand orders of one user look the same user up a thousand times.

**The read.** `Reading::Lookup` gains `kept: bool`. The executor keeps, for the step,
the rows a lookup gave after the step's own filter, by the bytes of its templates'
values (`subquery::key_of`'s encoding): `KEPT_LOOKUPS` (1,024) keys a step, the rows
counted against `Loops::left`, none dropped once full (as `Runner::answers` keeps a
subquery's). Rows still stream as read, accumulating a copy only while within
`Loops::left`, and are stored (for `kept`, or for the last key) only once the lookup
finishes normally within `Loops::left` and without error: so `LIMIT 1` and `EXISTS` still
stop early, a failing lookup keeps nothing, and a single huge key never exceeds
`HOLD_BYTES`. A kept lookup's rows come in the order they were read, so nothing moves.
The last key and its rows are kept whether or not the plan says `kept`: two outer rows
side by side with one value cost one lookup.

**The heuristic.** `kept` where the outer rows are expected to hold each value at least
`KEPT_FROM` (2, to start) times (`outer / min(outer, values) >= KEPT_FROM`) and the
expected kept cost beats unkept, with `values` the product of `Guess::values` of the bare
outer columns the templates read (capped at `outer`; not `kept` where a template reads no
bare outer column to price). Because nothing is evicted past `KEPT_LOOKUPS`, values past
that bound miss on every outer row:

```text
lookups = min(outer, values)                                        if values <= KEPT_LOOKUPS
        = min(outer, KEPT_LOOKUPS + outer * (1 - KEPT_LOOKUPS / values))   otherwise
cost    = lookups * per + KEPT * outer
```

**Not kept:** a chain's link and a lookup read in its index's order (their rows are
read as the loops ask); a lookup whose templates take a set (its key would be the set).

## 7. Lookups a batch at a time

**Today.** Within one outer row a lookup's ids are sorted and read by id or by one
walk; across outer rows nothing is. So a lookup whose outer rows come in no order reads
its rows at random: 470 to 720 rows walked each at 1,000,000 rows past the block cache,
where the estimate prices a row at 90 (the heuristics plan's part five and its gate
2).

**The read.** `Reading::Lookup` gains `batch: bool`. The loops are cut at the step: the
steps before it run as loops of their own and their joined rows are gathered, up to a
batch; each one's ranges are made and its ids read from the index; every id of the
batch is sorted, each once, and read by id in id order or by one walk, as `by_id` and
the ids' `Span` say; then each outer row of the batch, in the order it came, is given
its rows (its own ids, sorted, as today) and the steps after run for it. The joined rows
come exactly as today.

- **A batch** grows from `BATCH_FIRST` (16) outer rows, doubling to `BATCH_ROWS` (1,024)
  or `BATCH_IDS` (16,384) ids, so that a `LIMIT` with no sort key reads little past its
  rows.
- **Its bytes** (the outer rows gathered, and the rows read) count against
  `Loops::left`; past it the batch ends early.
- **Reading ahead must not fail a statement that runs today.** The steps before
  evaluate their conjuncts for outer rows the loops may never reach (a `LIMIT` with no
  sort key, an `EXISTS`, a scalar subquery's second row). So an error met while a batch
  is gathered ends the batch at that outer row and is kept, and is raised only when the
  loops come to it, every outer row before it run and the loops not stopped. Making an
  outer row's ranges (a value that can fail, section 5) is the same. Nothing of the
  lookup's own rows is evaluated ahead: its filter and its joining conjuncts are tried
  when their outer row is run, in today's order.
- **A `LEFT JOIN` starting at the batched step** (`fills[g].first == q && fills[g].last == q`):
  `fills[g].before` is evaluated for each gathered outer row before making ranges; an outer
  row whose `before` fails is marked to emit its NULL fill in order with no lookup, and
  `matched[g]` and `fills[g].after` run per outer row as its rows are walked.
- **A `Made::Scan` in a batch** (section 5): if an outer row's `ranges_for` yields
  `Made::Scan`, the step holds its table once (within `Loops::left`) and serves that outer
  row from the held rows, while other outer rows in the batch still use their index ids.
- **At most one batched step per join** (the first eligible step, so `Loops::run` is cut
  once and batch frames never nest on the stack).
- **Not batched:** a step inside a group that starts before it (the group's flag is an
  outer row's), or a multi-table group starting at it (`fills[g].first == q && fills[g].last > q`);
  a chain's link, a lookup in its index's order and any join read in its
  keys' order (their budget counts the first table's rows as they are read); a lookup
  `kept` whose `values <= KEPT_LOOKUPS` (section 6 wins: it reads fewer rows, while a kept
  lookup that mostly misses past `KEPT_LOOKUPS` is not barred from batching); the one-row
  budget of the tests.

**The heuristic.** A lookup is batched where its table has at least `BATCH_LENGTH`
(300,000, `BY_LENGTH`'s first point, where a row at random first costs more than one in
id order) rows and at least `BATCH_FIRST` outer rows are expected to reach it. The
estimate is unchanged: it already prices a lookup's rows as rows in id order, which
batching makes nearer true.

## 8. Part one's `EXPLAIN`

- A keyed hold: under `hold`, `keyed by: p.k = u.age` (the key's conjuncts, joined by
  `AND`), before `joining:`, which stays.
- A value: written as its expression, `index orders_user: user_id = u.id + 1`, `user_id
  = (subquery 0)`, `note LIKE u.name`.
- A lookup kept: `kept by: u.id`. A lookup batched: `batched`.
- `EXPLAIN ESTIMATE`: a keyed hold's line gains `keyed`, a kept lookup's `for N
  values`.

## 9. Aggregates from an index

**Today.** Every aggregate reads the rows its `WHERE` keeps (`plan/group.rs`: `Ids::
Sorted` by any access; `exec/group.rs`, `groups`). `SELECT count(*) FROM users` scans.

A grouping with no `GROUP BY`, on one table, no `DISTINCT` inside an aggregate, is
answered from an index where **every** aggregate it writes is one of the three below
and its `HAVING` reads only its aggregates. `Group` gains `from_index:
Option<Box<Answered>>`, one answer an aggregate. Else it reads as today.

**The row it shows.** A group shows the row of its one `min` or `max` (`group.shown`,
checked directly rather than counting `min`/`max` in `group.aggregates`, since
`proofs::merged` can merge `min(a), min(a)` while leaving `shown` as `None`), else
its first row by id. An end's row is known; the first row by id of a `WHERE`'s ranges
is not, without their ids. So the grouping is answered from an index only where
`group.shown.is_some()`, or it names no column outside its aggregates. `SELECT
count(*), name FROM users` reads as today.

- Where a column outside the aggregates is named (`group.shown.is_some()`), the index
  for `min(c)` or `max(c)` must have **no unfixed column after `c`** (unless the prefix
  and `c` form a unique NOT NULL key): a trailing column orders ties by that column
  rather than by row id. Where no column outside the aggregates is named, trailing
  columns are allowed, and `max` needs no second search (the last slot gives the value).
- Where a column outside the aggregates is named and `c` is nullable (and NULLs lie in
  the range), an empty non-NULL range does not mean "no row": if rows exist with `c IS
  NULL`, `exec/group.rs` shows the first row by id (not NULLs). With no filter left (and
  no trailing column after `c`), the first slot of the NULL point is that row; with a
  filter left, the read is taken only where `c` is non-NULL in the range (or falls back).

**`count(*)`, and `count(c)` of a NOT NULL column.**

- No `WHERE`: `index_len` of the table's first index. A table with no index is walked
  with no column read (section 13).
- A `WHERE` an index's ranges answer whole (every conjunct answered and out of the
  filter): the sum of `index_count` over the ranges, which never overlap.
- A `WHERE` some conjunct of which stays in the filter: as today.
- `count(c)` of a nullable column that is the index's next column after its points:
  `index_count` over each range with its lower bound tightened to at least
  `Excluded([points..., NULL])` (one count, never undercounting when the `WHERE` already
  bounds `c`, and 0 where `c` is fixed to NULL).

**`min(c)` and `max(c)`**, `c` a bare column, the aggregate's collation the column's
own: an index whose columns are the `WHERE`'s single-point (`fixed`) prefix and then `c`
(multi-point `IN` prefixes read as today).

- `min`: the first slot of the range past the NULLs of `c`. `max`: the last slot where no
  column outside the aggregates is named; else the first slot of the last run of equal
  values, found by one search from the last slot's value, so that the row is the tied row
  of the lowest id, the row `max` keeps today.
- The value: the entry's, where section 14 gives it; else the row's, read by id, one
  row. Where the grouping shows a row (`shown`), that row is read by id.
- Bounds on `c` itself cut the range and change nothing else.
- **With a filter left**: the range is read in its order (backwards for `max`) until the
  first row the filter keeps: the ordered-reads plan's read of one table with `c IS NOT
  NULL`, one key and `LIMIT 1`, taken by its margin, with its budget, and falling back
  on today's read (if a grouping has two extremes and either gives up, the whole grouping
  falls back). For `max` where a shown row is needed, the row found gives the value and
  the row shown is the first row of that value's run that the filter keeps, read forwards
  from the run's first slot, the row found at the latest.
- No row (neither non-NULL nor NULL in the range): the one group of NULLs, `count` 0, as today.

**Its `EXPLAIN` lines**, under `group`, one an aggregate, in place of the read's:
`count(*) from: the length of index users_pkey`; `count(*) from: index users_age: age >
35`; `min(age) from: the first of index users_age: all`; `max(at) from: the last of
index orders_user: user_id = 1`, and with a filter left the ordered read's own lines
(`ids: reverse index order`, `gives up after`) under it. A subquery's edges: `subquery
0, its edges from: index plain_k: all`.

**An uncorrelated quantified comparison's edges** (`x > ALL (SELECT k FROM t)`). Where
the subquery is a bare column of one table, no grouping, no `LIMIT` or `OFFSET`
(`window.is_none()`), and its `WHERE` is answered whole (no residual filter) by a
single-point prefix (and optional bounds on `k`) of an index whose next column is that
column, compared in the column's collation (or `By::Numbers`): `Runner::edges` fills
`Edges` from the index and reads no row but the two ends': whether the range has a row
(`rows`), whether its NULL point has one (`null`), and the least and greatest values
(`ends`). `block::finish_all` passes the comparison's `By` (or marks `ends` on the
finished `Node::Query`), and `EXPLAIN` writes it.

**What it costs.** A count: `choose::count`'s price. An end: a search and, where the
row is read, a row by id; `max`'s second search. So `SELECT count(*) FROM orders WHERE
user_id = 7` is about 100 rows walked at 1,000,000 rows where today it is a search and
100 rows by id, some 9,100; `SELECT min(age), max(age) FROM users` is three searches and
two rows where today it is the table. These are taken wherever they apply, with no
weighing: each reads less than any read of the rows.

## 10. A grouping by hops

**Today.** `SELECT status, count(*) FROM orders GROUP BY status` reads every row.

**The read.** A grouping whose keys are bare columns, the first columns of an index
after its `WHERE`'s single-point (`fixed`) prefix (as stage 7's `conditions::groups_read`
finds them, by `order::held`), every aggregate a `count(*)`, a `count` of a NOT NULL
column, or a `min` or `max` of the index's next column `c`, no filter left: one group a hop.

- The first slot of the range gives a group's keys (the entry's value, or its row's, by
  id); `index_count` of the keys' point is its `count(*)`; the point's two ends are its
  `min` and `max`, as section 9 has them; the next hop starts past the point.
- **The row a group shows.**
  - With `group.shown.is_some()` (one `min` or `max` written): that end's row, as
    section 9 finds it (so when any non-aggregate/non-key column — or a non-binary TEXT
    key — is named, the index must have no column after `c`, and for a group whose `c` is
    all NULL its shown row is the first slot of `(points..., keys..., NULL)`). When a
    non-binary TEXT key is named alongside `min`/`max`, its displayed spelling comes from
    the shown row, not the hop's first slot.
  - Else (`group.shown.is_none()`): the group's first row by id, which is its first slot
    only where the index's columns after the points are the keys and no more (the slots
    of equal keys are then in id order). So a grouping by hops without `group.shown` is
    taken where its index is of the points and the keys alone, OR it names no column but
    its keys and aggregates AND every named key compares bit-identical on equality
    (non-TEXT or `binary`, not e.g. `nocase`, whose displayed spelling depends on the
    shown row).
- The groups come in the index's order, which is the order the map gives them in, so
  the rows are today's, in today's order. `HAVING` is evaluated for each group as it is
  produced; a `LIMIT` stops the hops (counting groups kept after `HAVING`) only where
  `order.is_empty() && !distinct`.
- `Group::backward` reads the hops from the far end.

**The heuristic.** A group costs a hop (`guess.search`), a count (`choose::count`) and its
ends (`guess.search` each), plus `by_id` for each row read (a key not in the entry, or a
shown row): some `2 * search` (260 at 1,000,000 rows on a prefixed index, and much higher
on an unprefixed TEXT index where `guess.search` includes `probes * PROBE`). So it pays
only where groups are few beside rows: five statuses of 1,000,000 orders cost some 1,300
rows walked against 1,000,000, and 10,000 users cost 2,600,000 against the same.

- **Analysed**: the groups are the statistics' values of the index's first columns.
  Taken where `EXPECTED_TIMES` times their cost is within the read of the rows, with a
  budget of that many hops; past it the grouping falls back on today's read.
- **Not analysed**: taken on trial, with a budget of hops costing `TRIAL_SHARE` (an
  eighth, to start) of the read of the rows, so that a table of many groups loses an
  eighth at most and one of few gains all of it.

Stage 7's grouping read in its keys' order reads the rows, and only under a `LIMIT`;
this reads none, and is weighed first.

**Its `EXPLAIN` lines:** `group by status, by hops of index orders_status`, then
`gives up after: N groups, then: its rows` and the fallback's read.

## 11. Several indexes for one table

**Today.** One index a read. `WHERE age = 30 AND city = 'x'` reads `users_age` and
filters; `WHERE age = 30 OR city = 'x'` and `WHERE age < 35 OR age > 45` scan
(`conditions::one_column` makes an `IN` only of an `OR` of points of one column, and
`usable_at` has no arm for an `OR`).

**The read.** `Access::Merged(Box<Merged>)`: `parts`, each an index and its ranges, and
`all`. The executor gathers each part's ids sorted, and meets them (`all`) or joins
them, dropping an id that comes twice; the result is read as any `Ids::Sorted` list is,
by id or by a walk as `by_id` says of its span. So the rows come in row id order, as a
scan's and one index's do.

**An `OR`** (each top-level `OR` conjunct, after `factored` and `one_column`, produces a
candidate): each arm is a conjunct or an `AND` of them, and a part is the best read of an
arm's own conjuncts (`index::candidates` over them: `candidates[0]` by the rule, or the
cheapest candidate where the arm is numbered). If any arm has none, or there are more
than `MERGED_INDEXES` (4) arms, there is no read. The `OR` stays in the filter whole, so
a part need only give every row its arm keeps. Two arms on one index are two parts. For
counting (`numbers::counting`), a merged candidate is counted where its total ranges across
all parts are within `COUNTED_RANGES` and `COUNT_TIMES` times their combined count price
fits in the table's length.

**An `AND`**: up to `MERGED_INDEXES` (4) candidates of the block's conjuncts on different
indexes, greedily added to the best single read, each answering conjuncts (and families)
**disjoint** from those already answered by earlier parts (so the independence product
below does not double-count a shared column). What each answers leaves the filter as it
does for one index.

**It reaches** a query of one table, a join's first table and held tables (their own
read, `numbers::picks`, whose `OwnRead` carries a merged or skipped read beside a single
index, and `conditions::by_cost` gathers lengths whenever merged or skipped candidates
exist even if no single-index candidate does), an `UPDATE` and a `DELETE` (through
`conditions::picked`). `order::access` leaves `Access::Merged` and `Access::Skipped` as
`Ids::Sorted`. Not a lookup, a made read, a read in an index's order, or a grouping in
order.

**What it costs**, where the parts are counted or analysed:

```text
joined = sum(search * ranges_i + SLOT * rows_i) + min(by_id * sum(rows_i), length)
met    = sum(search * ranges_i + SLOT * rows_i) + min(by_id * both, length)
both   = length * product(rows_i / length)        (the parts taken as independent)
```

**The heuristics.**

- **An `OR`, by cost** against the scan and any other candidate, where its parts are
  numbered; where the table is picked by the rule, taken only where nothing else takes
  anything (it stands in for a scan, and the executor's walk bounds what it can lose to
  the slots read).
- **An `AND`, by a bound on what it can lose.** Two columns that go together make
  `both` no smaller than one part, and nothing the planner reads says so. So a part is
  added to the best single read only where reading it (`search * ranges + SLOT * rows`)
  costs at most `MET_SHARE` (a quarter, to start) of that read's cost, and the estimate
  says the two together are cheaper. A wrong guess of independence then loses a quarter;
  a right one, on the entry of `docs/remaining_work.md` (100,000 rows, 2,000 each, 10
  both), reads 4,000 slots and 10 rows where one index walks the table.

**Its `EXPLAIN` lines**, under `search users`: `any of:` (an `OR`) or `all of:` (an
`AND`), then an `index` line a part, as one index's is written, and `ids: sorted`.

## 12. Past a first column

**Today.** An index on `(status, at)` does nothing for `WHERE at = 20`: `index::walk`
stops at a first column with no condition.

**The read.** `Access::Skipped(Box<Skipped>)`: the index, how many first columns it
passes over (one: assumption 15), the ranges the walk makes of the columns after, a
budget of hops, and the fallback's filter. The executor hops along the first column: the
first slot past the last value gives the next (the entry's value, or the row's by id;
NULL is a value); the ranges under that value are read for their ids; and so on to the
index's end. The ids are sorted and read as any `Ids::Sorted` list. Past the budget the
ids are dropped and the table is scanned, every conjunct in the filter.

**The heuristic.** A hop is a search, and each value's ranges a search each, plus a row
by id where the first column's value is not in the entry, plus reading the matched slots
and rows:

```text
cost = values * ((1 + ranges) * search + hop_row) + SLOT * rows + min(by_id * rows, length)
```

where `rows` is the rows the suffix conjuncts are expected to match (so a skip never beats
a scan when the suffix keeps most of the table).

- **Analysed**: `values` is the statistics' count for the index's first column. A
  candidate like any other, taken by cost where `EXPECTED_TIMES` times its cost is
  within the best other read's, with a budget of `EXPECTED_TIMES * values` hops.
- **Not analysed**: where the block would scan, on trial: a budget of hops costing
  `TRIAL_SHARE` of the scan.

**Its `EXPLAIN` lines:** `index orders_status_at, past status: at = 20`, then `gives
up after: N values of status, then: a scan`.

It reaches what section 11 reaches. SQLite 3.50.4 takes the same read only after
`ANALYZE` (`SEARCH orders USING INDEX orders_user (ANY(user_id) AND at=?)`, section
23).

## 13. Only the columns named

**Two calls in `tables`**, on `Tx` and `View` alike:

```rust
impl Table {
    /// The live columns named, for `get_of` and `rows_of` (`Error::NoColumn`). An empty
    /// slice is allowed (reads no column values). `Chosen` carries the table id and
    /// schema so `get_of` and `rows_of` refuse a mismatch (`Error::TableChanged`).
    pub fn choose(&self, columns: &[&str]) -> Result<Chosen, Error>;
    /// Whether an entry of the index gives its first column's value (section 3): true
    /// where the index exists, `stored.prefixed()`, and its first column is INTEGER,
    /// REAL or BOOLEAN; `false` otherwise.
    pub fn entry_value(&self, index: &str) -> bool;
}
impl Tx /* and View */ {
    /// The row's values of the chosen columns, in the order chosen. A large value of a
    /// column not chosen is not read, and an inline one is passed over.
    pub fn get_of(&self, table: &Table, chosen: &Chosen, row: u64)
        -> Result<Option<Vec<Value>>, magoi::Error>;
    /// `rows`, each row its chosen columns.
    pub fn rows_of(&self, table: &Table, chosen: &Chosen, from: u64)
        -> Result<Rows<'_, ..>, magoi::Error>;
    /// `index_range`, each item `Result<(u64, Option<Value>), magoi::Error>`: the row id
    /// with its first column's value where the slot's prefix is the whole value (`Some(
    /// Value::Null)` for `[0; 8]` on BOOLEAN; `None` for an index without a decisive
    /// prefix, and for `[0; 8]` on INTEGER or REAL).
    pub fn index_entries(&self, table: &Table, index: &str,
        from: Bound<&[Value]>, to: Bound<&[Value]>) -> Result<IndexEntries<'_>, magoi::Error>;
    pub fn index_entries_rev(..) -> ..;
}
```

Nothing stored changes, and the merge names none of it. What `get_of` saves is in
`value.rs` (`decode_body_of`, which skips over unchosen inline cells without allocating a
`Value` while still checking row framing) and `handle.rs` (skipping `Shape::load` for
unchosen large columns). An entry of a row is at most `MAX_ROW` (1,024) bytes, so the
walk itself costs what it did.

**The read.** Each source of a block has the list of its columns named outside its own
`WHERE` conjuncts (`output`, `order`, `group`, `fills`, `joining`, and any captured value
of a subquery they hold), made on the `Block` once the pass and its subqueries' marks are
done, before reads are picked (not via `block::node_parts`, which walks finished `Node`s).
For any candidate read, the source's needed columns are that list unioned with the columns
named in that candidate's residual filter — so a column named only in a `WHERE` conjunct
an index answers and removes from the filter is not counted as needed (allowing section
14's `alone` read on `DELETE FROM users WHERE city = 'x'` or `SELECT 1 FROM users WHERE
city = 'x'`). Where the list is not every column, the source is read with `get_of` and
`rows_of`, and the values are placed at their columns' places in the joined row; the
places of the others are never read.

**A held table holds the columns named**, and no others: `Loops::hold` copies them (into a
compact row whose slots `Loops::place` and `Keyed` map back to their columns' positions),
and `held_bytes` counts them. The estimate's `ROW_BYTES` (128) for a table held becomes
`ROW_BYTES` times the share of its columns named, at least `NAMED_BYTES` (32): so a
table that was read again past `HOLD_BYTES` may now be held, and keyed.

**A write.** An `UPDATE` reads the columns its assignments' values, residual `WHERE`, and
`ORDER BY` name; a `DELETE` those its residual `WHERE` and `ORDER BY` name, and none where
the ranges answer its `WHERE` whole with no `ORDER BY` (section 14).

There is no choice in it and no heuristic: it is on wherever the switch is. Its `EXPLAIN`
line, under a read that leaves a column out: `columns: id, name`.

## 14. An index read alone

A source is read from its index alone where every column the block names of it is one
the index gives with no row (section 3): none; the index's first column, where
`Table::entry_value`; a column the read's points fix, of a type where equal is the same
value.

- **No column named.** `EXISTS` and a semi-join's made read, `count(*)` (section 9), a
  `DELETE` whose ranges answer its `WHERE` whole: the ids, or the first id, and no row.
  A correlated `EXISTS (SELECT 1 FROM orders o WHERE o.user_id = u.id)` is today a
  search and a row by id an outer row, and becomes the search.
- **The first column.** `SELECT age FROM users WHERE age > 35`: the range's entries. A
  slot of all zeros on BOOLEAN is `Value::Null` (no row read); on INTEGER or REAL it reads
  its row.
- **A fixed column.** `SELECT user_id, count(*) ...` under `user_id = 7`, and a lookup's
  table of which only the joined column is named: the value is the point's.
- **A lookup and a made read** the same way: `Reading::Lookup` and `Access::Made` say
  `alone`.

**The order of its rows.** With no sort key the entries are sorted by id before they are
given (and any zero-prefix rows are resolved after sorting by id, by `by_id` or a walk),
so the rows come as today. With keys the index holds (`order::held`), they are given in
its order: **an order read with no `LIMIT`**, with no row by id (but zero-prefix slots)
and no sort (`conditions::picked` even with `filter: None`, `order::access`, and
`exec/order.rs` accept `window: None` for an `alone` index read, weighed against a scan
including the cost of any zero-prefix NULL rows, and falling back past a by-id budget if
an uncounted nullable column turns out mostly NULL). That is what the ordered-reads plan's
assumption 2 waited for, and all of it that the slots allow.

**What it costs.** `search * ranges + SLOT * rows`, and `by_id` for the share of slots
whose rows are read (the count of the NULL point over the count of the range, where the
range holds it and the table is counted; else one value's share). It is a candidate of
`numbers::pick` and `conditions::by_cost`, forced in the oracles by `Pick::Nth`, and
needs no margin: it reads the slots its other read would read, and no rows.

Its `EXPLAIN` line: `rows: none read` under the `index` line, or `rows: age from the
index`.

## 15. What moves behind it

Three things earlier stages decided rest on a held set tried row by row, and are
measured again with the key on (section 19, part A):

- **Stage 6's rule** (`sub::rule_takes`, its step 5 gate and the heuristics plan's
  section 8): "a set where an index answers the correlation" lost where the set was
  held and `n` values were tried for each of `n` rows (10^10 tries at 100,000), and the
  rule was written to keep out of it. `MANY_VALUES`, `SET_MAKING` and the bound on a
  set's rows were set there. Part four's statements run again; gate 1 keeps the rule or
  widens it, by the numbers.
- **`Weigh::Chosen`**, the estimate's weighing the same gate left a test's choice (the
  slower way in 52 of 149 statements): run again, since the set's cost was its largest
  error.
- **Rule 14's select item** (stage 7's gate 2: never made a join where the block sorts
  whatever) and **`docs/sql-rule14-items-plan.md`**, not built, whose review said its
  loss largely goes once a held set is keyed. Part seven B's rule 14 forms run again
  with the key; gate 1 decides whether gate 2's rule stands, and whether that plan is
  withdrawn, built as written, or folded into what the gate decides (assumption 20).

Nothing of the three is changed before the gate.

## 16. What a statement gives

The same rows, in the same order where it has no `ORDER BY`: a key gives its matches in
held order, merged and skipped ids are sorted, a kept or batched lookup's rows come in
the outer rows' order, an index alone is sorted by id, a grouping by hops gives its
groups as the map does and shows the map's row. So every read of the plan but one may
stand under `Block::ordered`. Two exceptions, both already true of stage 7's reads:

- **Ties, under keys read from an index alone** (section 14) and for a `min` or `max`
  with a filter left: equal keys come in the index's order. Not taken under
  `Block::ordered`.
- **A statement that failed may give rows.** A row a read never reaches is not
  evaluated: a count evaluates no row, an end reads one. A lookup's value that fails is
  the one place a read could fail where today's does not, and section 5 closes it.

**The row a `max` shows among its ties** stays the first (section 9). SQLite 3.50.4, run
on 1 December 2026: `SELECT max(a), n FROM t` over two rows tied at the greatest `a`
showed the first with no index and the second with an index on `a`; here it shows the
first today, and will with the index read (assumption 12).

## 17. The plan, the switch and the stack

**The switch.** `Choices::new_reads: Option<NewReads>`, a struct of one field a read
(`keyed`, `values`, `kept`, `batched`, `counted`, `ends`, `hops`, `merged`, `skipped`,
`named`, `alone`), one for each heuristic of section 19 (`keyed_over_lookup`, `hold_scan`,
`kept_from`, `batch_length`, `on_trial`, `or_by_cost`, `met_share`, `named_bytes`, plus
`order::expected_times()` for hops), `slots` (section 2's term in `read_cost`) and
`margin` (off: a new read is taken wherever it applies, the first way, nothing weighed,
for the tests), with `NewReads::ALL` and `NewReads::NONE`. `Choices::new_reads()` is the
one place it is decided, as `in_order()` is: `NONE` for the reference, and under an order,
reads or lengths a test gives unless the test says otherwise. Under `Block::ordered`, only
the two tie-changing reads (section 14 in index order and section 9 filtered `min`/`max`)
are withheld, not all of `NewReads`. `for_subqueries` passes it on settled. Under `NONE`
every plan is the plan before this one. A new read is a candidate, forced by `Pick::Nth`
(the counts plan's section 15).

**The stack.**

- `Access::Merged` and `Access::Skipped` are boxed whole; `Reading::Held`'s `keyed` and
  `Group`'s `from_index` are an `Option<Box<_>>`; `kept`, `batch` and `alone` are bytes
  in variants already wide. `Node::Query` and `Node::Join` gain no field.
- A key's values and a template's `Operand::Made` hold an `Arc<Bound>` (or share any
  subquery via `Arc<Subquery>`, as `RowColumn` already does), so that a conjunct that
  stays in the filter (a keyed conjunct, or a failing value such as a correlated scalar
  subquery) never clones a subquery's plan; non-subquery expressions cloned into a filter
  are still measured within `MERGE_NODES` and `MERGE_HEIGHT` first. So no plan is held
  twice, and correlated scalar subqueries work in both sections 4 and 5.
- Every walk of a plan's expressions (`block::node_parts`, `is_finished`, `existing`,
  `explain.rs`) goes through a key's values and a part's ranges.
- The new frames (the probe, the batch's loop, the hops) are under a subquery's run at
  every level: each a function of its own, not inlined, holding a loop. The batch cuts
  `Loops::run` in two calls, not one inside the other.
- `depth` gets a shape a read, nested as deep as `SQL_DEPTH_NEST` allows, on 448 KiB:
  a keyed hold whose key is a correlated scalar subquery; a batched lookup; a grouping
  by hops; a merged and a skipped read; what overflows is listed at step 15.

## 18. Tests

- **`join_oracle`**, a seventh check: each statement with every key forced, with `kept`
  and `batch` forced, and with each off, against the reference, rows and order exactly;
  at the three factors and under the one-row budget. Its generator draws, by a second
  generator of its own (`support`'s rule), an equality on a column with no index, on
  TEXT in `nocase`, between an INTEGER and a REAL (no key), with NULLs on both sides,
  an expression and a correlated scalar subquery as a value, a value that fails
  (`+` at the edge of INTEGER) over a table that is empty and one that is not, and a
  `LIKE` whose pattern is an outer column, with and without a stem.
- **`sub_oracle`** and **`subjoin_oracle`**: every set keyed and not.
- **`oracle`** (the twins `ix` and `sc`): `Access::Merged` for every `OR` and `AND` its
  generator draws over two indexes, `Access::Skipped`, and an index alone, each forced
  by `Pick::Nth`, at factors 0 and `u64::MAX`, the skip under a budget of one hop.
- **`group_oracle`**: counts, ends and hops against the map, rows and order exactly,
  the shown row among them; over no row, over all NULLs, in `nocase`, with ties, a
  `max` with a filter that drops the first of its ties, and each form section 9 and 10
  turn away for the row shown (read as today).
- **A batch that reads ahead**: a `LIMIT` with no sort key, an `EXISTS` and a scalar
  subquery over a batched lookup whose later outer rows fail, each giving today's rows
  and no error.
- **`order_oracle`**: an index alone under keys, by its rule of ties.
- **`write_oracle`**: an `UPDATE` and a `DELETE` through a merged and a skipped read,
  and a `DELETE` that reads no row.
- **`tables`' tests** (`indexes`, the model of fifteen indexes): `index_entries` and its
  reverse against `index_range` and the rows, for random bounds, NULLs, the lowest
  INTEGER and a REAL of all zeros' prefix, on a `Tx` and a `View`; `get_of` and
  `rows_of` against `get` and `rows` for random choices, a large value chosen and not
  (the record read counted), a dropped column, a stale handle.
- **Tests of their own** (`tests/new_reads.rs`): each read's conditions as a table of
  cases; each cost of this plan worked by hand from the prices; each heuristic with its
  field on and off and at its number's two sides; `note` showing no row read where the
  plan says none.
- **`explain`**, `explain_round` and `support::check_text`: each new line.
- **Script files**, in the folders there are (assumption 21): `joins/`, `select/
  aggregates.sqltest` and `group-by.sqltest`, `index/`, `subqueries/`, and
  `explain/joins.sqltest`, `single.sqltest`, `groups.sqltest`, `subqueries.sqltest`.
- **The deliberate breaks** (step 15): the key sorted by value alone (matches out of
  held order); a NULL key kept; a key taken across `By::Numbers`; a failing key value not
  falling back on an empty held table; a failing lookup value's conjunct (or a column
  after it) let out of the filter; a kept lookup keyed without one of its values; a
  batch giving its rows in id order; a batch raising an error of an outer row the loops
  never reach (`LIMIT 1` over a first table whose second row fails); a count taken with
  a `LIKE` left in the filter; `count(c)` subtracting NULLs on a range that already
  excludes NULLs; `max` read from the last slot when a column outside aggregates is named;
  `min` or `max` showing a row from an index with a trailing column; `min` or `max`
  returning NULLs instead of the first row by id on an all-NULL group; a `max` with a
  filter left showing a tied row the filter drops; `count(*)` beside a bare column
  answered from an index; quantified `edges` ignoring `LIMIT`; a group by hops showing
  its first slot on an index with a column after the keys (or returning wrong casing for
  a `nocase` TEXT key); `min` not passing the NULLs; a joined list of ids not dropping
  its twins; a skip that passes over the NULL value; a zero prefix on INTEGER/REAL read
  as a value; a column named only by a captured value or `ORDER BY` of a write left out.
  Each must fail a test.

## 19. The measurement and the gates

Part eight of `tests/costs.rs` (`sql_costs_part_eight`), run by hand on the laptop
server as the parts before it, at 100,000 and 1,000,000 rows, analysed and not: each
statement as chosen, with its read off, and with it forced.

- **The prices**, first: a range's entries read against the same rows walked (`SLOT`);
  a search of a key of 100 to 1,000,000 held rows, INTEGER and TEXT (`KEY`); a kept
  lookup answered (`KEPT`).
- **A**, before gate 1: a join on a column with no index, 100 to 100,000 rows a side,
  1 and 100 matches a row; the same against the lookup where an index is there, the
  outer rows 1 in 1,000 to all of the table (where the keyed hold takes over); the
  three new values, each as a lookup and as a key; a lookup `kept` at 1, 2, 10 and
  1,000 outer rows a value; **the subquery joins plan's part four and part seven B's
  rule 14 forms again** (section 15).
- **B**, before gate 2: a lookup batched and not at 100,000 to 3,000,000 rows, its
  outer rows in id order and at random, 1 and 100 rows a lookup (`BATCH_LENGTH`,
  `BATCH_ROWS`); a grouping by hops at 5, 1,000 and 100,000 groups; an `OR` of two
  indexes, each arm 1 in 10 to 1 in 10,000 of the table; an `AND` of two, independent
  and going together; a skip past a column of 5, 1,000 and 100,000 values; an index
  alone, a tenth and all of a table, with and without NULLs; a table with a large value
  nothing names, read and held.

**The heuristics.**

| Heuristic | Section | The case it judges | Number, to start | Set by | Gate |
| --- | --- | --- | --- | --- | --- |
| A keyed hold in place of lookups | 4 | Outer rows that would read a share of a table | `KEY`, 0.1 | The prices, A | 1 |
| A lookup that scans holds its table | 5 | A value with no range, a set too large | none | A | 1 |
| Lookups kept where values repeat | 6 | An outer column of few values | `KEPT_FROM`, 2; `KEPT_LOOKUPS`, 1,024 | A | 1 |
| Lookups batched past the cache | 7 | Rows by id at random | `BATCH_LENGTH`, 300,000; `BATCH_ROWS`, 1,024 | B | 2 |
| A grouping by hops, on its statistics | 10 | Few groups beside rows | `EXPECTED_TIMES`, 4, as it is | B | 2 |
| A read on trial | 10, 12 | The same on a table not analysed | `TRIAL_SHARE`, an eighth | B | 2 |
| An `OR` by cost | 11 | Arms that keep few rows | `SLOT`, 0.1 | The prices, B | 2 |
| An `AND` by what it can lose | 11 | Columns that may go together | `MET_SHARE`, a quarter; `MERGED_INDEXES`, 4 | B | 2 |
| A held row's bytes by its columns | 13 | A table held of few of its columns | `NAMED_BYTES`, 32 | B | 2 |

Each has a field in `NewReads`. With it off its section is as it would be with no
heuristic: a lookup wherever it is cheaper by the estimate; a scan walked for each
outer row; the last key alone kept; no batch; hops and a skip only on statistics; an
`OR` only by the rule; no `AND`; `ROW_BYTES` as it is.

**Gate 1** (step 6, after part A): sections 4 to 6 on by default or not, each; `KEY`,
`KEPT` and `KEPT_FROM`; stage 6's rule, `Weigh::Chosen` and rule 14's item, each kept or
changed; `docs/sql-rule14-items-plan.md`. **Gate 2** (the end of step 14, after part B): sections 7 and 9
to 14, each; `SLOT` and whether it stays in `read_cost`; the other numbers. A section
or a heuristic a gate drops stays built behind its switch and is entered in
`docs/remaining_work.md`.

## 20. Documentation

- `docs/client/sql.md`: what a join holds and how it is tried (the key); the values a
  lookup takes, and what a value that fails does; lookups kept and batched; what an
  aggregate reads (`count`, `min`, `max`, a grouping by hops), and the row a `max`
  shows; what a query reads through an index (several indexes, a first column passed
  over, the columns named, an index alone and when a row is read all the same); an
  order with no `LIMIT`; each heuristic and its number; each new line of `EXPLAIN` and
  `EXPLAIN ESTIMATE`; `SLOT`, `KEY` and `KEPT` beside the estimate's numbers.
- `docs/client/tables.md`: `Table::choose` and `entry_value`, `get_of`, `rows_of`,
  `index_entries` and its reverse, what each reads; `introduction.md` section 4 if a
  call of `sql` changes (none is planned).
- `.claude/rules/sql.md`: the status, `plan/choose.rs`, `plan/index.rs`,
  `plan/conditions.rs`, `plan/group.rs`, `exec/join.rs`, `exec/group.rs`, the `Choices`
  paragraph, "Adding a form of expression" (a value, a key), and its `paths`.
  `.claude/rules/tables.md`: the two calls, the tests, and its `paths`.
- `.claude/rules/client-guide.md`: this plan's rules in the `sql` and `tables` rows.
- `AGENTS.md`: the plan in the `sql.md` line, and "Plans not built yet".
- `docs/remaining_work.md`: section 8's stage 8 and each point it names, section 3 (the
  assumptions and the gates), and what section 22 leaves.

## 21. Build order

Part one, which needs nothing of `tables`:

1. **The switch and the prices.** `Choices::new_reads`, `NewReads`; `SLOT` in
   `read_cost`; the list of columns a block names of each source (read by nothing yet).
   The plans the slot's term moves are listed.
2. **A held table keyed**: the plan, the probe, its bytes, the cost, `EXPLAIN`,
   `join_oracle`'s seventh check; a set keyed with it. The suite's plans it moves are
   listed.
3. **A value from the outer row**: the three values, as a lookup's and as a key; the
   value that fails; a lookup's scan held.
4. **Lookups kept.**
5. **The prices and part A.**
6. **Gate 1**, section 15's three decisions with it.

Part two and part three:

7. **`count`, `min` and `max` from an index**, and the quantified comparison's edges.
8. **A grouping by hops.**
9. **Several indexes**: the `OR`, then the `AND`.
10. **Past a first column.**

Part four:

11. **`tables`**: the two calls, their tests, `docs/client/tables.md`.
12. **The columns named**: the reads, the hold, the writes.
13. **An index alone**, and the order with no `LIMIT`; sections 9, 10 and 12 take an
    entry's value where they read a row for it.
14. **Lookups batched**; **part B and gate 2.**
15. **The stack and the deliberate breaks.**
16. **The guide, the rules files and the tidy-up.**

Step 1 rests on nothing. Steps 2 to 4 rest on it; 3 on 2 only for a value as a key.
Steps 7 to 10 rest on step 1 alone, and 8 and 10 share the hop. Step 11 rests on
nothing; 12 and 13 on it. Each of 3, 4, 8, 9, 10, 12, 13 and the batch of 14 can be
left out alone.

## 22. Later, and not part of this plan

- **An index that holds its columns' values**, in `tables`: a slot of every column's
  value needs a list of slots whose width is known when the index is opened (the same
  need as the column layout of `docs/remaining_work.md`, "The table model"), TEXT
  values of any length somewhere, and the merge's whole-table and catch-up paths,
  `load_table` and `analyze` written for it. With it: a read alone of any column of an
  index, an order with no `LIMIT` for them, and a held table read from an index.
- **A join through the order of two indexes.** As the slots are, it spares a lookup's
  search an outer row (130 of 220 rows walked at 1,000,000 rows) and still reads each
  row by id; a keyed hold of the same table costs a walk and some 2 an outer row. So it
  is beaten by section 4 wherever the table can be held, and pays only past
  `HOLD_BYTES`, or with the index above.
- **A key on a bound** (`a.x < b.y`), its matches then in the key's order; and a key of
  a hash, which needs a function a collation gives beside its comparison ("Groups and
  `DISTINCT` rows are held in a `BTreeMap`").
- **A held table kept between a correlated subquery's runs**, its key with it, which
  section 4 makes worth more.
- **A batch across a group's edge**, under a join read in its keys' order, and of a
  made read's runs.
- **Hops and skips past more than one column**; a grouping by hops with a filter left
  or with `sum` and `avg`; a `SELECT DISTINCT` by hops.
- **An `AND` weighed by a sample**: the first slots of each part met, to see whether the
  columns go together, before the rest is read.
- **An `OR` inside an arm, and one that leaves the filter** where every arm is answered
  whole.
- **Several indexes for a lookup and a made read**; a skip as a lookup.
- **A count's two positions handed to the read** (the counts plan's section 15), which
  an index alone would use twice.
- **A large value read in part**, and a row's mean size in the statistics, for
  `ROW_BYTES`.
- **`SLOT` by the index's form** (8 or 16 bytes a slot), and by the block cache.
- **A semi-join's and an anti-join's group of the loops**, the quantified comparisons
  made joins, and the rest the subquery joins plan leaves.

## 23. What I checked

**Read:** `AGENTS.md`; `docs/remaining_work.md`, sections 1, 3 in part, 5's entries
this stage names and 8 whole; `.claude/rules/sql.md` and `tables.md`;
`docs/sql-rule14-items-plan.md` whole; `docs/sql-ordered-reads-plan.md` to its section
1, its sections 14 to 22 and the head of its assumptions; the heuristics plan's section
10; the passages of the counts, estimate and statistics plans that name stage 8. Of
the source: `model/tables/index.rs` (the module's documentation, `Form`, `Ix`,
`len` to `range_as`, `prefix`), `schema.rs` (`Index` and its constructors: a prefix
by default on INTEGER, REAL and BOOLEAN, and `plan/schema.rs` calls `Index::primary`,
`unique_key` and `new` with no form asked), `handle.rs` (the index reads, `get`,
`rows`, `live_values`, `rows_in`), `store.rs` (`get`, `load`); `exec/join.rs` (`enter`,
`cursor`, `looked_up`, `hold`, `ids`, `place`, `next_at`); `plan/choose.rs`
(`read_cost`, `gathered`, `Problem::step`); `plan/index.rs` (`Operand`, `Form`,
`Template`, `template`, `operand`, the head of `walk`); `plan/conditions.rs`
(`one_column`); `expr/aggregate.rs` (`State::take`, `end`); `exec/subquery.rs`
(`Runner::edges`).

**Checked during the 1 December 2026 review** (resolving what the first draft had not
read): `plan.rs` (`Access`, `Reading`, `Step`, `Group`, `Choices`, `InOrder`, `Tuning`);
`choose.rs` (`SEARCH_BY_LENGTH`, `PROBE`, `BY_LENGTH`, `HOLD`, `TRY`, `count`,
`Guess::values`, `Problem::step`); `numbers.rs` (`gather`, `picks`, `counting`, `pick`,
`OwnRead`); `conditions.rs` (`picked`, `by_cost`, `groups_read`, `factored`,
`one_column`); `plan/group.rs`, `exec/group.rs`; `plan/block.rs` (`node_parts`,
`finish_all`, `one`); `plan/join.rs` (`readings`, `Fallback`); `plan/order.rs` and
`exec/order.rs`; `plan/write.rs`; `plan/proofs.rs` (`merged`); `plan/estimate.rs`
(`sound`); `expr.rs` (`Bound::fails`); `expr/eval.rs` (`order`, `Edges`, `Set`,
`RowSet`); `exec/subquery.rs` (`key_of`, `Runner::edges`); `model/tables/value.rs`
(`decode_body`); and `model/tables/index.rs` (`check_key`, `target`, `compare`,
`positions_as`, confirming that `Bound::Excluded(&[Value::Null])` works as written).
Still to read at their steps: `plan/sub.rs`, `tests/costs.rs`, and the oracles.

**Ran**, 1 December 2026, the `sql` binary built in release at `58e428d`, on a scratch
database (`users` of `id`, `name`, `age`, `city`, indexes on `age` and on `city`;
`orders` of `id`, `user_id`, `at`, `total`, `note`, an index on `(user_id, at)`;
`plain` of `id`, `k`, `v`, no index; three rows each), `EXPLAIN` of twenty-two
statements and `EXPLAIN ESTIMATE` of one. What they showed of today: a join on `p.k = u.age`, on `o.user_id = u.id +
1`, on `o.note LIKE u.name` and on a correlated scalar subquery each holds the later
table with the conjunct `joining:`; `count(*)` scans, and under `age > 35` searches
`users_age` with `ids: sorted` under `group`; `min(age), max(age)` scans; `max(at)`
under `user_id = 1` searches and `shows: the row of max(at)`; `age = 30 AND city = 'x'`
reads `users_age` and filters; both `OR`s and `at = 20` scan; `GROUP BY user_id` with
`count(*)` and with `max(at)` scans; a `DELETE` under `age > 35` searches. And SQLite
3.50.4 (the Python module's), `EXPLAIN QUERY PLAN` of sixteen of them on 2,000 and
20,000 rows after `ANALYZE` (a seventeenth, `> ALL (subquery)`, it does not parse): an automatic covering index for the join with no index, a
covering index for the counts, the ends, the groupings and the `EXISTS`, `MULTI-INDEX
OR` for both `OR`s, one index for the `AND`, `ANY(user_id) AND at=?` for the skip, a
lookup for `u.id + 1` and for the correlated scalar; and the two `max` statements of
section 16.

**Not run:** nothing of this plan is built, and nothing was timed. Every number of the
plan's own is by hand, from the prices as `choose.rs` documents them.

## Assumptions

**All twenty-two settled as written, 1 December 2026.** The four that set the plan's reach
(1, 2, 11 and 12) were confirmed directly by you as written; the remaining eighteen (3 to
10 and 13 to 22) were settled as written at your request after the source review (each
fits the layer's invariants, existing collation/order contracts, and the two-gate
measurement process).

1. **One plan for the stage**, its reads built behind switches and kept or dropped at
   two gates. *Other choice:* three plans, as stage 5 was: the joins (sections 4 to 8)
   first, the aggregates and one table's reads (9 to 12), then `tables` and the rows
   (13 and 14).
   **Confirmed by you as written, 1 December 2026.**
2. **An index's slots stay as they are.** A read of an index alone is what section 3
   lists. *Other choice:* an index that holds its columns' values, a stored format of
   `tables` with its merge (section 22), planned first, and sections 13 and 14 after
   it.
   **Confirmed by you as written, 1 December 2026.**
3. **A held table is keyed wherever an equality joins it**, with no least number of
   rows: a key of three rows costs nothing, and one rule is one plan's text. *Other
   choice:* keyed from a number of held rows, the executor deciding by the rows it
   holds.
   **Settled as written, 1 December 2026** (deterministic `EXPLAIN`, negligible cost on
   short tables).
4. **A key is a sorted list of places**, searched. *Other choice:* a hash, which needs
   a hash from each collation.
   **Settled as written, 1 December 2026** (`Collations` has no hash; sorting by
   `(key, place)` preserves held order naturally).
5. **The lookup gives way to a keyed hold by the estimate alone.** *Other choice:* the
   lookup kept wherever an index answers, as today, and the key only where none does.
   **Settled as written, 1 December 2026** (gated behind `keyed_over_lookup` at Gate 1).
6. **`SLOT` is priced in every read of an index**, `read_cost`'s term, so that the new
   reads are weighed on equal terms. *Other choice:* priced only inside the new reads,
   no existing number moved.
   **Settled as written, 1 December 2026** (even weighing against single-index reads;
   decided at Gate 2).
7. **A value that can fail is taken**, its outer row read as today where it does fail.
   *Other choices:* only values `Bound::fails` clears; or taken with the exception
   written in the guide (a statement may fail where its lookup would have found
   nothing).
   **Settled as written, 1 December 2026** (`Bound::fails` flags arithmetic, casts, calls
   and scalar subqueries, so excluding them would gut section 5; the review's
   `Instance::Always` and probe fallbacks keep error semantics exact).
8. **Equalities only in a key.** *Other choice:* a bound too, where the block is not
   `ordered`, its matches in the key's order.
   **Settled as written, 1 December 2026** (preserves held row-id order everywhere).
9. **A lookup's scan holds its table**, today's `Made::Scan` with it. *Other choice:*
   only for the new values.
   **Settled as written, 1 December 2026** (one path in `exec/join.rs`, strictly better
   for oversized `IN` sets too).
10. **Lookups are kept by a heuristic on the outer column's values**, the last key
    always. *Other choice:* every lookup kept, 1,024 keys.
    **Settled as written, 1 December 2026** (with section 6's miss-aware cost formula and
    streamed `Loops::left` bounds).
11. **Lookups a batch at a time are in this plan**, last, behind a heuristic on the
    table's length. *Other choice:* left for later: the keyed hold and the kept lookup
    take the cases within `HOLD_BYTES`.
    **Confirmed by you as written, 1 December 2026.**
12. **A `max` shows the row it shows today**, the first of its ties, at one search more.
    *Other choice:* SQLite's, the index's last slot, the guide then saying that the
    row a `max` shows among ties follows the read.
    **Confirmed by you as written, 1 December 2026.**
13. **Every aggregate of a grouping answered from an index, or none.** *Other choice:*
    each alone, the rest from one read of the rows.
    **Settled as written, 1 December 2026** (if any aggregate walks the rows, reading all
    aggregates in one pass is simpler and no slower).
14. **A grouping by hops and a skip are tried on a table not analysed**, within
    `TRIAL_SHARE` of the read they stand in for. *Other choice:* only on statistics.
    **Settled as written, 1 December 2026** (bounded 1/8 worst-case loss, gated behind
    `on_trial` at Gate 2).
15. **A skip passes one column.** *Other choice:* any number, by the statistics of the
    index's first columns together.
    **Settled as written, 1 December 2026** (multi-column distinct products rarely beat a
    scan).
16. **An `OR` stays in the filter whole**, and an `AND` is met only within `MET_SHARE`.
    *Other choices:* an `OR` out of the filter where every arm is answered; an `AND`
    by the estimate alone.
    **Settled as written, 1 December 2026** (avoids partial-arm filter/error bugs on `OR`
    and correlated-column blowups on `AND`).
17. **The merged and skipped reads reach `UPDATE` and `DELETE`**, as every read of one
    table does. *Other choice:* queries alone.
    **Settled as written, 1 December 2026** (inherited directly via `conditions::picked`
    and `exec::taken`).
18. **The columns named are read wherever the switch is on**, with no weighing. *Other
    choice:* only where the table has a column that can be large (TEXT or BLOB).
    **Settled as written, 1 December 2026** (shrinks held rows and `HOLD_BYTES` usage even
    on numeric tables).
19. **An index alone sorts its entries by id where nothing asks for its order**, so
    that a statement's rows come as today. *Other choice:* in the index's order, the
    rows of a statement with no `ORDER BY` then following the read.
    **Settled as written, 1 December 2026** (preserves the row-id-order invariant across
    all accesses and oracles).
20. **`docs/sql-rule14-items-plan.md` waits for gate 1**, and is not built before it.
    *Other choices:* built first, as written; or withdrawn now.
    **Settled as written, 1 December 2026** (decided by Part A's re-measurements with
    keyed sets).
21. **Script tests in the folders there are.** *Other choice:* a folder of their own,
    `sqltests/reads/`, as joins have.
    **Settled as written, 1 December 2026** (keeps `sqltests/` organized by SQL feature).
22. **Eight new numbers, each starting unmeasured** (`SLOT`, `KEY`, `KEPT`,
    `KEPT_FROM`, `BATCH_LENGTH`, `TRIAL_SHARE`, `MET_SHARE`, `NAMED_BYTES`), with the
    bounds `KEPT_LOOKUPS`, `BATCH_FIRST`, `BATCH_ROWS`, `BATCH_IDS` and
    `MERGED_INDEXES`, set at the gates. *Other choice:* the measurement of the prices
    first, before any read is built.
    **Settled as written, 1 December 2026** (matches stages 5–7: build behind switches,
    verify with oracles, then measure and tune at Gates 1 and 2).

## Implementation notes

**Step 1: the switch and the prices** (1 December 2026). `plan.rs`: `Choices::new_reads:
Option<NewReads>`, `NewReads` a struct of section 17's twenty-one fields (eleven reads, eight
heuristics, `slots` and `margin`) with `ALL` and `NONE`, and `Choices::new_reads()` the one
place it is decided (`NONE` in the reference and under an order, reads or lengths a test
gives, unless the test gives it; else `ALL`), passed on settled by `for_subqueries`.
`Tuning::slots`, set by `Choices::tuned()` only where `NewReads::slots` is on too, so that
`Tuning::NONE` (a test's, or the reference's) prices no slot. `plan/choose.rs`: `SLOT` (0.1, to
start) and `slots`, a term of `read_cost` for an index's ranges.

Choices the build made: **the slot is priced in the ordered reads' own costs too**: the
weighings that cost a read in an index's order by hand (`conditions.rs`' four, `ordering.rs`'s
first step under the cut, a chain's lookup in `choose.rs`), so that a read in order and a
read sorted are weighed on equal terms (assumption 6); not stage 6's run of a made read
(`sub::rule_takes`' `run`), which section 15 leaves as it is until gate 1, an item for that gate;
and **the list of the columns a block names is built before step 7**, whose counts and ends ask
whether a grouping names a column outside its aggregates, not at step 1 with no reader.

What it moved (the step's stop rule): one plan that is not a tie broken, put to the user, who
kept `SLOT` and went on (1 December 2026): `tests/ordered.rs`' `the_margin`, `SELECT id FROM p
WHERE z = 1 ORDER BY w LIMIT 4`, turned away by the margin before (11 + 1,024 against 11 +
1,000), is now read in `p_zw`'s order with a budget of 16, the read sorted paying its 600 slots;
the test's case past the margin is now `LIMIT 5`. One tie broken: `numbers.rs`' `x = 1 AND v = 5`
on 20 rows reads `a_v` (1 slot) over `a_x` (5), and with `slots` off still `a_x` (the test checks
both). Every other move is an estimate's number: `estimates.rs`, `in_order.rs`, `numbers.rs`,
`statistics.rs` and `sqltests/explain/estimates.sqltest` (blessed, its costs alone). 1,427 lib
tests pass.

**Step 2: a held table keyed** (1 December 2026), section 4. `plan.rs`: `Reading::Held::keyed:
Option<Box<Keyed>>` (its `Debug` form leaves it out where there is none), `Keyed` a list of
`KeyPart`s, each the held source's column, the place of its equality among `joining`'s
conjuncts (`joining_conjuncts`, the operands of `join::and`'s `AND`), which operand is the
value, and the collation. `plan/join.rs`: `readings` keys a later held step where
`NewReads::keyed` and not under the reference: each joining conjunct that waits for nothing,
of those evaluated (no implied one), that `key_part` takes (`column = value`, the column a
bare one of the table, the value a bare column of a table before it, or with
`NewReads::values` any expression that reads none of the table's columns, a correlated scalar
subquery among them; `By::Index` in one type, TEXT in a collation the handle has). The
fallback's loops (`fallback_of`) are keyed as any. `exec/join.rs`: `Held::Rows` holds a `Key`,
made at the first probe (`made_key`: the places whose key has no NULL, sorted stably by
`Collations::compare` in each part's collation; 8 bytes a place counted against
`Loops::left`, past it `Key::Dropped`, every held row tried; `Dropped` too where a part's
values are not of one type, which no plan gives), and `probe` (not inlined): each part's
value evaluated from the joined row (NULL: no row; an error: every held row tried, so that
`joining` fails only where a row reaches it; a value not comparable with the key's type: every
held row), then the run by two `partition_point`s, walked by `Cursor::Run` in held order.
`plan/choose.rs`: `KEY` (0.1, to start), `Costed::keyed`; `Problem::step` prices a table held
with a key's conjunct at it (`Problem::key_part`, the same test as `readings`) as section 4
has it, the key in `whole`, `joined` on the matched rows; and weighs a lookup against that
cost, or with `keyed_over_lookup` off against the cost unkeyed, as before. `Numbers::new_reads`
carries the switch to the estimate. `explain.rs`: `keyed by:` under `hold` (the key's
equalities joined by `AND`, before `joining:`), and `held and keyed` in its estimate line
(`Stepped::keyed`, its `Debug` form leaving it out where false).

Choices the build made: **the key holds no expression**: its values are read from the
equalities in `joining`, so that no subquery's plan is held twice (section 17's `Arc` is not
needed), and no walk of a plan's expressions changes; **the key's bytes are not in the
estimate's `again`**, which is `ROW_BYTES` a row as before; **a value of another type than the
key's tries every held row**, which a plan of one type never gives.

What it moved (the step's stop rule), put to the user, who kept the key and had the tests pin
the reads they were written for (1 December 2026): five plans where the loops sorted with a
table held and keyed now beat the reads stage 7 took on these tables of 200 to 4,000 rows:
`sqltests/explain/joins.sqltest`'s `a-chain-past-the-first-table` (reblessed: `scan orders, hold
customers keyed by o.user_id = c.id`); `in_order.rs`' `a_chain_passes_over_a_link_that_ends_it`,
`a_chain_of_two_links`, `a_join_that_holds_the_first_keys`, `the_margin_turns_a_join_away`
(`users` scanned and `orders` looked up, 6,758, against `orders` scanned and `users` held and
keyed, 2,901), and, found under them, `a_join_read_in_its_keys_order` and
`a_chain_past_the_first_table`: each runs with `NewReads { keyed: false, ..ALL }` (`unkeyed()`)
and checks the keyed plan taken with it on (`keyed_sorted`). `sub_joins.rs`'
`weighed_by_the_estimate`, section 10's table of the subquery joins plan (the set's estimate
falls from 312,000 to 14,543 with its join keyed), runs unkeyed: section 15's gate 1 item.
`block.rs`' `stage_1()`, the plans as at `5dcec8c`, takes `NewReads::NONE` (its join that
groups put `b` first, keyed). Every other move gained a `keyed by:` line, a `held and keyed`
and a number: `block.rs`, `estimates.rs`, `explain.rs`, `proofs.rs`, `sub_joins.rs` and
eleven statements of `sqltests/explain/` (`estimates`, `joins`, `subjoins`, `subqueries`).

Tests: `join_oracle`'s seventh check, `a_keyed_join_gives_what_its_reference_gives` (a generator
of its own over four tables of small domains, one empty: section 18's equalities, values and
conjuncts; every read forced and each of `keyed`, `values`, `kept` and `batched` off, the loops
as written, lookups and the reads chosen, at three factors, three budgets of bytes and the
one-row budget, against the reference in order): 212 statements ran and 88 failed, 1,878 plans
keyed, 21,200 runs held. `subjoin_oracle`: each statement as written with every set keyed, at
three factors, failing only where the reference fails. `new_reads.rs` (new):
`which_equalities_key_a_held_table` (eleven conditions, with the values and without, the key
off, a group, the reference), `a_keyed_hold_costs` (section 4's cost by hand, keyed and not),
and `a_key_gives_the_rows_every_held_row_gives` (five keys at four budgets: whole, the key's
bytes exactly, one byte short of them, and short of the rows). The stack: every shape of
`depth` but the known one passes on 448 KiB. 1,431 lib tests pass.

**Step 3: a value from the outer row** (1 December 2026), section 5. `plan/index.rs`:
`Operand::Known(Box<Known>)`, a value known from the outer row (`is_known`: an expression that
reads a column of another source and none of the table's, not a bare column or a constant, a
correlated scalar subquery among them), in a comparison `in_order` for the column
(`Form::Value`); and `Form::Stem` (a `LIKE` whose pattern is such a value and whose escape is a
constant, in the column's own collation). `template` takes them where `look_up` is given
`values` (a lookup's alone: a made read's conjuncts read no outer column), a comparison's
leaving the filter only where `Bound::fails` says it cannot fail, a stem's never. `Known` is
`Pending` (its conjunct's place among those `look_up` was given, and which operand, `Side`)
until `join::readings` puts in `Own` (the expression, its conjunct out of the filter) or
`Joining` (its place among the step's `joining` conjuncts, which it stays in), so that no
expression of the plan is held twice. `shape`: a point leaves the filter only where its
template does, and nothing after a point that may drop out (`Template::may_drop`: a stem, a
known value that can fail) does. `never_scans` takes no template that may drop. `known_values`
evaluates a lookup's known values for the outer row in hand (an error of one that can fail: no
bound from it, `Instance::Always`); `instantiate` puts them in, a stem's range made as a
constant pattern's is (a NULL pattern never TRUE; no stem, a pattern that does not read, or a
collation with no end function: no bound). `Looked::weighed`: the conjuncts it answers and
those of its known values. `plan.rs`: `Reading::Lookup::looking: Looking` (`scan_held`, set from
`NewReads::hold_scan`; its `Debug` form leaves it out where it is the default). `exec/join.rs`:
`enter` evaluates a lookup's known values (`Loops::known`, not inlined) before its cursor, and
probes a keyed hold (`Loops::keyed`, not inlined) itself, so that neither runs a subquery under
`cursor`'s and `ranges_for`'s frames; a lookup whose ranges come to a scan holds its table once
(`scan_held`, the rows its own filter keeps, within the budget, by `hold_stream`, shared with
`hold`) and tries the held rows for that outer row and every later one that scans.
`plan/choose.rs`: `Guess::values` (a join's, from `NewReads::values`) weighs `c = value` of a
known value as an equality (`known_of`) and a stem's `LIKE` a sixteenth; `ranges_cost` weighs a
lookup's rows by `Looked::weighed`; a lookup pays its known values' subqueries once an outer
row besides their conjuncts' runs on the rows tried. `explain.rs`: a known value written as its
expression (`index o_user, for each outer row: user_id = u.id + 1`, `note LIKE concat(u.name,
'-%')`), `templates` given the step's `joining`. `plan/block.rs`: `template_parts` walks an
`Own` value's expression.

Choices the build made: **a known value refers to its conjunct, not a copy** (section 17's `Arc`
is not needed: no plan is held twice, and the stack measures alike); **values over captured
values alone are no lookup's or made read's**, as before (the subqueries plan's assumption 21):
a known value reads an outer column; **known values are evaluated before the lookup's ranges
are made**, where the plan evaluated each in its template's turn: an error of one is caught
either way, so only the order of a subquery's runs differs; **a stem's collation is not asked
for an end function when the plan is made**: with none, it gives no bound when the read opens.

What it moved: nothing the suite pins (1,433 lib tests pass).

Tests: `new_reads.rs`: `values_known_from_the_outer_row` (the three values each a lookup,
written as their expressions, held with the values off; their rows the reference's in order,
and as chosen as a set) and `a_value_that_fails` (`u.id + 9223372036854775800` overflowing for
23 of 30 users: in `joining:`, failing as the reference fails, giving its rows where the
failing users are filtered first and over an empty table; the scan held once, 330 rows walked,
against 7,230 with `hold_scan` off). `join_oracle`'s seventh check draws them already (an
expression, a correlated scalar subquery, an overflow, a `LIKE` of an outer column).
`depth`: `new_reads_statements` and `new_reads_all`, a phase of its own after `in_order_all`
(the new reads forced, the loops as written, lookups): a keyed hold nested in its key's value,
a correlated scalar subquery, and a lookup nested in its known value, each as deep as the parser
takes, 8; both pass on 448 KiB, as every other shape but the known one. Before the probe and the
known values were taken out of `cursor`'s frame, 8 levels of the keyed hold and 7 of the lookup
overflowed the run (8 of each passed with the reads off).

**Step 4: lookups kept** (1 December 2026), section 6. `plan/choose.rs`: `KEPT` (0.5), `KEPT_FROM`
(2) and `KEPT_LOOKUPS` (1,024), to start; `Problem::kept_cost` prices a lookup kept by its values
(none for a chain's link or a set; with the margin off, kept wherever it applies; with it,
where `kept_from` is on, the lookup reads a bare outer column, the outer rows hold each value
`KEPT_FROM` times, the values the product of `Guess::values` of the bare outer columns its
templates read, capped at the outer rows, and section 6's cost, the lookups past
`KEPT_LOOKUPS` values each looked up, is below the cost unkept); `Problem::step` takes it for a
lookup's cost (so a kept lookup is weighed against the hold as kept), the joining conjuncts'
runs still paid for every outer row; `Costed::kept` holds the values it is kept for, and
`Problem::kept_lookups` reads the flags off the loops as planned. `plan.rs`: `Looking::kept`
and `Looking::last`; `plan/join.rs`: `Laid::kept`, from `kept_lookups` of the plan's loops and
of a fallback's, and `readings` sets `last` wherever `NewReads::kept` is on (not a chain's link,
not a set) and `kept` where the estimate kept it. `exec/join.rs`: `State::lookups`
(`Lookups`: the rows kept by key, up to `KEPT_LOOKUPS`, none dropped; the last key's; and the
lookup in hand's, `Gathering`); `lookup_key` (each value of the outer row the templates read,
known values among them, by `subquery::key_of`, now `pub(super)`; none where a known value
failed or the key is long); a key kept is answered by `Cursor::Kept` (rows its own filter
kept, tried against `joining`); else the rows its own filter keeps are gathered as they are
read (`gather`, each row's bytes against `Loops::left`, past it the gathering dropped), and kept
only when the cursor gives its last row (`lookup_ended`): so a `LIMIT` or an error keeps nothing.
`explain.rs`: `kept by:` under a kept lookup (the outer row's values its templates read), and
`looked up for N values` in its estimate line (`Stepped::values`). `note::kept_lookup`, for the
tests.

Choices the build made: **the bytes of the rows kept stay counted against `Loops::left`**, the
last key's given back when it is replaced; **the values of a kept lookup's estimate are the
guess's**, as `Guess::values` gives them.

What it moved (the step's stop rule), put to the user, who kept lookups kept on and had the
tests pin the reads they were written for (1 December 2026): on the suite's short tables the
guess (`ROWS_A_VALUE`, a tenth of the rows a value) makes every outer value repeat, and a kept
lookup now beats a keyed hold. `sqltests/explain/estimates.sqltest`'s `a-join` (`hold users
keyed`, 21, against `lookup users` by `users_pkey` kept, 19) and four statements of
`joins.sqltest` (`a-fill`, and `inferred-conditions`' three: `hold q keyed` against `lookup q`
by `q_k` kept; one with the loops' order turned, `search p` first) reblessed: five statements,
where the user had been told of three (the other two are later statements of those tests,
which stop at their first failure). `in_order.rs`: `unkeyed()` keeps no lookup too (its two
fallback tests check the fallback's lookup with it on, `unkeyed_kept()`), and
`the_same_loops_past_their_times` runs unkeyed (with lookups kept, its margin case is taken in
order, which it checks). `numbers.rs`' `explain_is_as_it_was` runs with no lookup kept (kept,
the count of `a_x`'s range turns the loops: `search a, hold b keyed` against `search b, lookup
a`), and checks `lookup a` uncounted with it on. `sub_joins.rs`' `weighed_by_the_estimate` runs
with `NewReads::NONE` (kept, the `EXISTS` set's estimate fell from 86,000 to 19,010).

Two items the user asked to be noted for gate 1 (1 December 2026): **(a)** `Guess::values` takes
every column of a `Source::Derived` as a tenth of its length (`(false, None)`), so a set made
first (`SELECT DISTINCT o.user_id ...`, some 1,000 rows of a column unique in fact) is guessed to
hold each value 10 times: `kept_cost` then prices the `users_pkey` lookup at 100 lookups where
it makes 1,000, and the set's estimate (19,010) falls below the `EXISTS` read through its index
(67,400), which would flip `Weigh::Chosen` falsely. Gate 1's measurement of `Weigh::Chosen` and
of stage 6's rule must not underprice a set's lookups some tenfold: a set's distinct or unique
columns should count as unique. **(b)** Whether the guess alone (`ROWS_A_VALUE` on a table not
analysed) should make a lookup kept at `KEPT_FROM` 2, or `KEPT_FROM` or a least number of outer
rows should keep short tables not analysed out of it.

Tests: `new_reads.rs`: `lookups_kept_by_their_values` (300 orders looking up 30 users: kept, 270
answered from the rows kept and 30 rows by id; the last key alone, none and 300; under `LIMIT
25` none kept and 25 rows; the rows the reference's in order), `the_last_key_kept` (30 users in
7 runs of one value: 23 answered by the last key; none with the read off) and
`a_kept_lookup_costs` (section 6's cost by hand against the cost unkept, `looked up for 30
values`, and with `kept_from` off not kept). `join_oracle`'s seventh check runs every statement
with `kept` on and off already. The helper `rows_read` reads every row by id (a factor of 0),
so that the counts are by id. 1,436 lib tests pass; `depth` passes on 448 KiB but the known
shape.

**Step 5: the prices and part A** (1 December 2026). `tests/costs.rs`: part eight
(`sql_costs_part_eight`, `SQL_COSTS_EIGHT` its groups): `prices_eight` (`SLOT`, an index's
entries read against the rows walked, INTEGER prefixed and TEXT; `KEY`, a key of 100 to `n` rows
made and probed, INTEGER and TEXT, a comparison in rows walked; `KEPT`, `n` lookups of one value
kept and not, the loops as written, against the outer rows alone); `eight_a` on `load_eight`'s
tables (`t` and `tn`, the same rows with indexes and without; `o{m}` from 100 to `n` outer
rows): the keyed join with no index, the lookup against the keyed hold, the three values each
as a lookup and as a key, a lookup kept at 1, 2, 10 and 1,000 rows a value; `eight_four`, part
four's statements again with the key on and off, as a set made and by the estimate; and
`eight_rule14`, part seven B's rule 14 forms again (`rule14_forms`, taken out of `seven_b`).
Each with its read on, off and forced, the plan off, analysed and not. Run on the laptop server
(`~/db_work/db-new-reads`, `~/db_work/eight-a.sh`, its output in
`~/db_work/results/sql_costs_eight_a.txt`): the prices and A at 100,000 and 1,000,000 rows,
part four's at 1,000 and 100,000 users, rule 14 at 100,000 rows.

The local check before it found two faults, fixed: `KEPT` measured a keyed hold (its ways now
force the lookup), and a `LIKE` whose pattern is a bare outer column was never a stem (step 3's
`template` took only expressions; now a bare outer column too, and `Guess::share` with it).

**Step 7: `count`, `min` and `max` from an index** (1 December 2026, built while part A ran;
steps 7 to 16 do not rest on gate 1), section 9. `plan.rs`: `Group::from_index:
Option<Box<Answered>>` (its `Debug` form leaves it out where there is none), `Answered` a
`FromIndex` an aggregate (`Count`: an index's ranges counted, its length where read whole;
`End`: a range past the column's NULLs, its first or last entry, `shows`, `exact`, and with a
filter left a `budget`), and `EdgesRead`. `plan/group.rs`: `answered` (no `GROUP BY`; a `HAVING`
of the aggregates alone; every aggregate `count(*)`, `count` of a NOT NULL column, `count` of a
nullable column the index's next after its points (`past_nulls`), or `min`/`max` of a bare
column in its own collation, the index's next column after the `WHERE`'s single points, none
`DISTINCT`; a column outside the aggregates named only where the group shows its one extreme's
row, and then no column of the index after the extreme's; a count only with no filter left; an
end with one where the block is not `ordered`, its budget `EXPECTED_TIMES` times the rows the
filter's share says it reads, by the margin only where that read costs no more than the read
as it is), `answered_cost` (a count's price, an end's search and row by id, twice for a `max`
that shows its row or whose value is not exact), `edges_read`. `plan/block.rs`: `one` answers a
grouping after its read is picked, its estimate's cost the answer's; `finish_all` marks an
uncorrelated quantified comparison's subquery whose plan allows it (`Subquery::edges`, its
`Debug` form leaving it out where there is none). `exec/group.rs`: `answered_rows` (counts by
`index_count`; ends by the first or last entry, the row by id, a `max`'s second search for the
first of its value's run, the NULL point's first for a group of NULLs that shows a row; with a
filter left `Kept::first` tries each entry's row within the budget, the plan's or the walk's,
and past it the rows are read and grouped as before). `exec/subquery.rs`: `Runner::edges` from
the index where the subquery says (`edges_read`: its range's first entry, its NULL point's, the
first and last entries past the NULLs). `explain.rs`: under `group`, a line an aggregate in
place of the read (`count(*) from: the length of index users_pkey`, `from: index users_age: age
> 35`, `the first of index ...`, `the last of index ...`), a filter left and its `gives up
after: N rows, then: the rows read and grouped`; a subquery's `its edges from: index t_k: all`.

Choices the build made: **an end's value is read from its row**, by id, until step 13 gives an
entry's value; **with a filter left a `max` that shows its row** reads forwards from its value's
run within the same budget; **a count with a filter left is read as before** (section 9 says so);
**the quantified comparison's edges are decided in `finish_all`** from the subquery's finished
plan and the comparison's `By`, and kept on the subquery (`Subquery::edges`), since its plan is
the subquery's and no field of a node may hold it.

What it moved: a grouping the indexes answer now writes its `from:` lines in place of its read:
`proofs.rs`' two (`SELECT DISTINCT count(*) FROM users`, `SELECT count(*) FROM users ORDER BY
count(*)`), `sqltests/explain/subqueries.sqltest`'s `min(k) from: the first of index u_k: all`;
estimates of a count answered from a length, 1 in place of a scan (`estimates.rs`, four); and
`group.rs`' `the_tail` (a `LIMIT` that does not stop a read now shown with a `sum`, and a count
answered with no row read). `support::check_text` reads an index named in a `from:` line.

Tests: `new_reads.rs`: `aggregates_answered_from_an_index_give_the_maps` (3,000 random aggregate
queries of no `GROUP BY` over 60 rows of small domains with NULLs, ties, `binary` and `nocase`
TEXT and five indexes, and an empty twin: 376 answered, 57 showing a row and 20 with a filter
left, each the rows of the map exactly, under the one-row budget too; with no filter left, no
row walked and two rows by id at most an aggregate), `aggregates_answered_from_an_index_explained`
and `a_quantified_comparisons_edges_from_an_index` (40 comparisons by `ANY` and `ALL` over a range
with values, with NULLs only, with none and over a whole index, and `nocase`, against the rows run;
a subquery with a `LIMIT` or a filter run as before). 1,439 lib tests pass.

Gate 1 items found so far: **a `LIKE` stem's share** (a sixteenth, section 5) makes a lookup by a
stem of one row lose to the hold: on the server at 100,000 rows `t.s LIKE o.p` held `o100` and
scanned `t`, 9,500,000 rows walked, where the lookup reads a search an outer row.

**Step 8: a grouping by hops** (1 December 2026, while part A ran), section 10. `plan.rs`:
`Group::hops: Option<Box<Hops>>` (its `Debug` form leaves it out where there is none), `Hops`
(the index, the `WHERE`'s single points as its `prefix` and its one range, the keys' places, a
`Hopped` an aggregate, `shows`, `first`, `budget`, `stop`) and `Hopped` (`Count`; `End` of the
index's next column, `max` and `exact` as section 9's). `plan/group.rs`: `hops` (keys bare
columns in their own collations, the index's columns after the points; no filter left; every
aggregate `count(*)`, `count` of a NOT NULL column, or `min`/`max` of the next column in its own
collation, none `DISTINCT`; the row shown as section 10 has it; on a scan the first index the
keys begin that gives the read, on a range its index or another of the same first columns; the
margin as section 10: analysed `EXPECTED_TIMES` times the statistics' groups within the read,
its budget that many groups and those groups' cost the block's, not analysed on trial,
`TRIAL_SHARE` of the read's cost), and `hops_weighed`. `plan/choose.rs`: `TRIAL_SHARE` (an
eighth). `plan/block.rs`: `one` tries the hops after section 9's answer, over its read's range,
the read as picked kept as their fallback (stage 7's in its keys' order where it was picked); a
block not estimated whose grouping may hop gathers its numbers (`hops_weighed`), as stage 7's
grouping read does (`conditions::by_groups`). `exec/group.rs`: `hopped` (a hop the first entry
past the last point, or the last before it read backwards, its row by id; `index_count` of the
point; an end as section 9's; the `HAVING` for each group, the stop counted in groups kept);
`from_indexes`, section 9's answer or the hops, which past their budget hand the plan back to
`grouped` for the read it holds. `explain.rs`: `group by
status, by hops of index orders_status`, and under it `gives up after: N groups, then: its
rows`. `support::check_text` reads the index of the hops line.

Choices the build made:

- **The budget is of groups**: the hop that finds no group past the last is not counted, so a
  budget of 3 reads a table of 3 groups whole.
- **A group's row is read by id**, its keys taken from it, until step 13 gives an entry's value.
  So the price of a group is a search, a row by id and each aggregate's (`choose::count`, an
  end's search and row, twice for a `max` that shows its row or is not exact).
- **Read backwards, the point's first row is read again (`Hops::first`) only where the row a
  group shows names more than its exact keys.** With none named but exact keys, any row of the
  group gives the same.
- **Read backwards with no stop, the `HAVING` is evaluated first to last, as the map does**, so
  that a failure is the one the sort meets (stage 7's section 15). A `HAVING` that can fail
  (`Bound::fails`) takes no stop backwards.
- **A block not estimated gathers its numbers to weigh the hops.** Section 10's heuristic needs
  the read's cost and the statistics, and a statement's own blocks are estimated only under
  `EXPLAIN ESTIMATE`. Without the gathering, the hops would be taken only there, and never when
  the statement runs. Only a block with keys some index holds side by side gathers (one
  `index_len`, and the statistics where analysed). The numbers move no pick:
  `groups_by_hops_give_the_maps` asserts that every plan as chosen is the plan with the hops
  off, but for the hops' own words.
- **The tests' one-row budget** sets a budget of one group on every grouping by hops, so that
  the fallback is run.

What it moved: two of stage 7's tests, kept on the new read as step 2's decision has it:
`in_order.rs`' `groups_read_backwards_fail_as_sorted` (`GROUP BY a ... ORDER BY a DESC` on `big`
is now read by hops backwards, and fails with the sort's error, which the test now asserts with
the hops on and off), and `a_grouping_in_order_stops_before_the_next_groups_arguments`, whose
stage 7 read is pinned with `NewReads::hops` off (the hops would read three groups' points). No
`.sqltest` file moved. The user kept both as written (1 December 2026), and left the tests owed
to section 18 (below) for step 15.

Tests: `new_reads.rs`: `groups_by_hops_give_the_maps` (3,000 random groupings of 80 rows of small
domains with NULLs, ties, `binary` and `nocase` TEXT, six indexes and an empty twin; keys after
a `WHERE`'s points or not, a `HAVING`, groups read backwards and a `LIMIT`; with the margin off,
225 read by hops, 78 showing a row, 56 backwards (9 reading a point's first again), 120 stopped,
113 under points and 63 in `nocase`, each the map's rows in order with no row walked, and under
the one-row budget the same rows given up and grouped; as chosen, the map's rows too) and
`groups_by_hops_explained_and_weighed` (the lines; the trial's budget of 2 groups on 2,000 rows
and none on 300, none with the trial off; analysed, 12 groups (`EXPECTED_TIMES` of 3) and the
block's cost the three groups', a group some 91 rows walked, which is the trial's price; 2,000
groups and 30 groups of 300 rows read as before; forwards and backwards, no row walked).

The stack: stage 7's "in order: a grouping nested (12)" overflowed its run on 448 KiB, read in
order with the hops off too: `grouped`'s frame had grown by steps 7 and 8's dispatches. They are
now one call of their own (`exec/group.rs`' `from_indexes`, not inlined), which `grouped` hands
the plan to whole, and the shape passes again. `depth.rs`' `in_order_all` runs stage 7's reads
with the hops off, and `new_reads_all` a grouping by hops nested 11 deep, run whole and under the
one-row budget given up onto the map (12 overflow, as the map's already do). Every shape but the
known one passes on 448 KiB.

Owed to section 18 by steps 7 and 8, for step 15: `group_oracle`'s counts, ends and hops (held
for now by `new_reads.rs`' two random tests against the map, which draw the same forms); script
cases in `select/group-by.sqltest`, `select/aggregates.sqltest` and `explain/groups.sqltest`; and
the `explain` test's lines for `from:`, `its edges from:` and `by hops of index`.

**Step 9: several indexes** (1 December 2026, while part A ran), section 11. `plan.rs`:
`Access::Merged(Box<Merged>)`, `Merged` (its `parts`, each a `Part` of an index and its ranges,
and `all`), its `Debug` form `Merged(...)`. `plan/choose.rs`: `MERGED_INDEXES` (4) and `MET_SHARE`
(a quarter). `plan/merged.rs` (new): `read`, the one place a merged read is made and weighed:
an `OR` of at most four arms, each through the best candidate of its own conjuncts, joined, the
`OR` left in the filter whole; an `AND`, the single read's candidate then each other candidate
on another index whose answered conjuncts and families are disjoint, met, each within
`MET_SHARE` of the single read's cost and cheaper together; section 11's costs (each part's
searches and a slot a row, then the rows by id or the table's length, the filter's conjuncts for
them; joined rows their sum, met rows the parts taken as independent). `plan/numbers.rs`:
`merged_counting` (an `OR`'s parts counted where their ranges together are within
`COUNTED_RANGES` and `COUNT_TIMES` their prices within the length, numbered where counted,
unique or analysed) and `count_parts`; `OwnRead::merged` (`MergedOwn`), weighed for each table of
a join in `picks`, its single read's cost as the pick has it (`own_cost`). `plan/conditions.rs`:
`picked` asks `merged::read` before `pick_at` takes the conjuncts, where the read is the rule's
or a candidate's and no read in an index's order, made read or fallback is taken; `by_cost`
hands its numbers and counts on (`Weighing`), so that nothing is read twice. `plan/choose.rs`:
`step` prices a merged own read by its rows and cost. `plan/join.rs`: `readings` reads a held
table or a first table through its merged own read, what its parts answer leaving the filter.
`exec.rs`: `merged_ids` (each part's ids sorted, met or joined, twins dropped) and
`read_merged`, read as `Ids::Sorted` ids are; `exec/join.rs`: `open`'s merged read, through
`sorted`, split from `ids`. `explain.rs`: `any of:` or `all of:`, a part's index line each, `ids:
sorted`. `order::access` and `group::in_row_id_order` leave a merged read as it is; section 9's
answers and section 10's hops turn it away.

Choices the build made:

- **Forced by the margin off**, not `Pick::Nth`: `Pick::Nth` keeps the list of reads it numbers,
  so that the tests that give it read as before.
- **Under a tail's keys and window** (`ORDER BY` with a `LIMIT`), no merged read is tried: an
  index read in the keys' order may stand (`order::access`), and `held.rs`' `LIKE` read in its
  index's order did.
- **An `AND`'s parts take the pick's counts** and are never counted again; the `AND` is taken
  only where each part is numbered by the pick (counted, a unique whole key, or analysed). An
  `OR`'s parts are new candidates, counted where `merged_counting` says.
- **Numbers are gathered for a block not estimated** only where a merged read can be made and the
  pick read none; the pick's own are handed on.
- **A join's rows past a merged read are the guess's**: no count stands for them.
- **A join's table that no single index takes**, whose `OR`'s arms each one does, is read through
  its parts in place of the scan (`OwnRead` of its first part's index, `merged` set).
- **Two arms on one index are two parts**, their ids joined, so that ranges of the two may
  overlap (`DELETE FROM t WHERE id IN (3, 30, 7) OR id BETWEEN 11 AND 13`).
- **The table's length is read through the first part's index**, for `by_id`.
- **The known limit reaches an `OR`**: a handle with a collation but not its prefix function
  picks the index, now for an `OR` whose arms it takes too; its parts are counted when the plan
  is made, and fail there.

What it moved, kept on the new read as step 2's decision has it (the user kept all five, 1
December 2026):
`picking.rs`' `the_forms_that_are_not_usable` (`c IS NULL OR c = 1`, now two parts of `t_c`,
asserted so) and `a_like_and_its_range` (`s LIKE 'a%' OR s LIKE 'b%'`, the same);
`delete.rs`' `through_an_index_by_id_and_by_a_walk` (its `OR` now deleted through two parts, at
both factors); `searches.rs`' `which_candidates_are_counted_by_price` (`p = 3 AND q = 7` now
met), pinned with `NewReads::merged` off; and `picking.rs`' `create_plan_opens_no_index`, whose
`OR` that scans is now `n LIKE '%a' OR n IS NULL` (the old one is read through the index, the
known limit above). No `.sqltest` file moved.

Tests: `new_reads.rs`: `several_indexes_give_the_scans_rows` (1,500 random `WHERE`s of `OR`s
and `AND`s of points, ranges, `IN`s, `IS NULL`s and stems over five indexes, alone and held in a
join: with the margin off 671 joined, 378 met, 215 in a join, each the reference's rows by id
and by a walk; as chosen, the same), `several_indexes_weighed` (the `OR` by cost, its cost
worked from the single reads' own estimates; beside a range, and with `or_by_cost` off; the
`AND` past `MET_SHARE`, and met with it off; not numbered, the `OR` only where the block scans;
the `EXPLAIN` lines) and `writes_through_several_indexes` (300 `UPDATE`s and `DELETE`s, 234
through merged reads, against the reference's table after); `oracle.rs`' twins run a merged
read at factors 0 and `u64::MAX` against the scan (10 as chosen); `depth.rs`' `new reads:
several indexes nested`, 15 deep.

The stack: `counted: subqueries nested, two candidates each` (15) overflowed its run on 448 KiB:
`exec::read`'s new arm held a result and a copy of its closure in a frame under every level of
subqueries. It now hands the read on whole by reference (`return read_merged(..., &mut each)`),
and `read_merged` and `merged_ids` are not inlined. Every shape but the known one passes on
448 KiB.

For gate 2: **an `OR` not numbered stands in for the scan whatever it costs** (section 11's
rule): on `u` of 30 rows, `k = 1 OR name = 'n3'` is estimated at 194 rows walked against the
scan's 30.

For gate 2 or the tidy-up (the user's note, 1 December 2026): **no merged read under a tail**
(`merged::read`'s `tail`) also turns one away under `ORDER BY ... LIMIT` where no index holds the
sort keys, so that the block scans and sorts; the check could be narrowed to where an index read
in the keys' order can serve the tail (`order::access`'s `for_the_order`, or a candidate that
holds the keys).

**Step 10: past a first column** (1 December 2026, while part A ran), section 12. `plan.rs`:
`Access::Skipped(Box<Skipped>)`, `Skipped` (the index, the ranges of its columns after the
first, `budget` in hops), its `Debug` form `Skipped(...)`. `plan/index.rs`: `past_first`, each
index of two columns or more whose first column no conjunct takes (its row points included),
walked as an index of its later columns alone (`Index::new` of them), ranked by the rule.
`plan/merged.rs` (now the module of a read in place of one index's) weighs a skip where no merged
read is taken: a hop is a search of the first column and its row by id, then a search a range
under each value; then a slot a row and the rows by id. Analysed (the statistics' values of the
first column), taken where `EXPECTED_TIMES` times that cost is within the single read's, its
budget `EXPECTED_TIMES` times the values; not analysed, where the block would scan, on trial
(`NewReads::on_trial`), its budget the hops `TRIAL_SHARE` of the scan pays for, estimated as the
scan; with the margin off, the first, with no budget. `numbers::OwnRead::merged` is now
`instead` (`numbers::Instead`, a merged read or a skip), so that a join's held and first tables
take a skip as they take a merged read; `picks` prices a table no index takes as its scan.
`exec.rs`: `skipped_ids` (from the index's start, the first slot past the last value gives the
next value, its row read by id, NULL a value; each range of the later columns under it read;
`None` past the budget, a hop of one under the tests' one-row budget), `read_skipped` (its ids
read as sorted ids are, `read_sorted`, shared with `read_merged`; past the budget, a scan).
`exec/join.rs`: `Loops::in_place`, not inlined, the merged and skipped reads of a step.
`explain.rs`: `index orders_status_at, past status: at = 20`, then, with a budget, `gives up
after: N values of status, then: a scan` after the filter.

Choices the build made:

- **Every conjunct stays in the filter**, those the skip's ranges answer too, so that its
  fallback is a plain scan, in a join's held table as alone (where a conjunct's columns stand
  at the table's place in the joined row, and a scan of the table could not test them). Section
  12's "the fallback's filter" is so the filter itself; the rows a skip gives are tested again.
- **A hop reads its row by id** for the first column's value, until step 13 gives an entry's
  value.
- **The trial's estimate is the scan's**: it gives up onto the scan whose share it spends.
- **A skip is weighed after the merged reads**, only where none is taken, and never under a
  tail (as the merged reads).
- **One column passed over** (assumption 15).

What it moved: nothing the suite pins (a skip is taken by default only on statistics, by cost,
or on trial where the block would scan; the suite's tables are too short to pay for a hop).

Tests: `new_reads.rs`: `skips_give_the_scans_rows` (800 random `WHERE`s on the later columns of
four indexes, NULLs and `nocase` first columns among them, now and then beside a condition on
the first column, alone and held in a join: with the margin off 789 read past a first column,
174 in a join, each the reference's rows by id, by a walk and under a budget of one hop given up
onto the scan; as chosen, the same; and `UPDATE`s and `DELETE`s through a skip against the
reference's table after) and `skips_weighed` (on trial at 2,000 rows and not at 400, nor with the
trial off; analysed, with searches priced at `SEARCH`, `s` of one value taken, its budget
`EXPECTED_TIMES` values, its cost a hop's two searches and row by id and its rows', and `s` of
five values not; the `EXPLAIN` lines; the rows the reference's every way); `oracle.rs`' twins
run a skip at factors 0 and `u64::MAX` and under a budget of one hop against the scan (none
taken as chosen on its short tables); `depth.rs`' `new reads: a skip nested`, 15 deep.

The stack: `counted: subqueries in FROM nested, each a DISTINCT joined` (16) overflowed its run
on 448 KiB once `Loops::open` held the merged and skipped reads' ids: they are now
`Loops::in_place`, not inlined, which `open` hands the read to whole. Every shape but the known
one passes on 448 KiB.

For gate 2: **a skip pays only on long tables.** A search past the first column compares rows
(its probes), some 785 rows walked at 20,000 rows on an INTEGER `(status, at)`, so that with 5
values of `status`, analysed, `at = 20` scans (four times the skip's cost, 5,051, is past 20,000);
and the trial at 2,000 rows has a budget of one hop.

After step 10, the review's: **`merged::read` stands aside under a test's `Pick::Nth`** (with
the margin on), so that `costs.rs`, `from_oracle` and `group_oracle` run each candidate's
plan as before. **Owed to section 18 by steps 9 and 10**, for step 15 with steps 7 and 8's:
`write_oracle`'s `UPDATE` and `DELETE` through a merged and a skipped read (held for now by
`new_reads.rs`' writes), script cases in `index/`, `explain/single.sqltest` and
`explain/joins.sqltest`, and the `explain` test's lines for `any of:`, `all of:` and
`, past `. **For step 16's `.claude/rules/sql.md`**: the places that read numbers for a block
not estimated now include `group::hops_weighed`'s and `merged::read`'s (a merged read or a
skip that can be made, where the pick read none).

**Step 11: the calls of `tables`** (1 December 2026, while part A ran), section 13's two calls
and section 3's entries. `tables.rs`: `Chosen` (a table's id, its schema, the stored slots
chosen) and `Table::choose` (live columns by name, `NoColumn`; a column named twice read
twice; none chosen reads whether the row is there), `Table::entry_value` (an index with
prefixes whose first column is INTEGER, REAL or BOOLEAN; `false` for no such index).
`value.rs`: `decode_body_of`, the cells of the slots chosen, refused exactly where
`decode_body` refuses (a cell not chosen passed over by its length, a TEXT one checked as
UTF-8, none made a `Value`), and `skip_cell`. `store.rs`: `Shape::get_of`, `scan_of` (the
store's `Rows` takes the slots chosen) and, for the tests, `loaded()`, the large values
`Shape::load` read. `handle.rs`: `Tx::get_of`, `rows_of`, `index_entries` and
`index_entries_rev`, and the same on `View`; `Rows` gives the chosen values where `rows_of`
made it; a `Chosen` of another table or schema is `TableChanged`. `index.rs`: `Ix::entries`
over `slots_as` (shared with `range_as`), `IndexEntries`, and `value_of_prefix`, the prefix
inverted (INTEGER and REAL but all zeros, BOOLEAN all zeros NULL, a BOOLEAN prefix no value has
`None`). `docs/client/tables.md`: the calls in section 3's tables and the view's list,
`Chosen`, section 4's "Only the columns chosen" and section 5's "An entry's first value", their
snippets run as written in a throwaway example.

Choices the build made: **a TEXT cell not chosen is still checked as UTF-8**, so that a row
`get_of` reads is one `get` reads (the plan says framing alone; the check allocates nothing);
**a column chosen twice is given twice**, its large value read twice.

What it moved: nothing (no SQL read takes the calls before step 12).

Tests: `tables/tests/indexes.rs`' model of fifteen indexes checks `index_entries` and its
reverse on a `Tx` and a `View` against an expectation from each row (the value, or none for
an index without prefixes, a TEXT or BLOB first column, NULL on INTEGER and REAL, the lowest
INTEGER and the REAL of all ones; NULL on BOOLEAN), and `entry_value` for each index;
`a_prefix_gives_back_its_value` (2,000 random INTEGERs and REALs of any bits and the edges);
`codec.rs`' `a_body_of_chosen_slots_reads_as_the_whole_body_does` (2,000 rows, large marks,
short rows read with fill values, random choices, every cut, a byte over and a random byte
changed refused by the one where by the other); `chosen.rs` (new): random choices against
`get` and `rows` on a view and on a transaction with its own inserts, updates and deletes, a
large value read only where chosen (`loaded`), a column added (its fill) and dropped, and a
choice of another schema or table refused.

**Step 12: the columns named** (1 December 2026, while part A ran), section 13. `plan.rs`:
`Source::Table`'s second field is now `As`, one pointer wide (`Option<Box<AsOf>>`), the alias
as written and the places of the columns the block reads of the table (`As::columns`, `None`
for every one), shown by no `Debug` form; `Target` holds an `As` beside its table for an
`UPDATE` and a `DELETE`. `plan/block.rs`: `name_one`, `name_join` and `name_write` set the
list where `NewReads::named`: every column an expression of the finished read names (every
filter that runs on the source, a fallback's and a second list's among them, its outputs,
sort keys and grouping, a subquery's captures among them through `Bound::columns`), and of a
join the outer columns a lookup's values take (`outer_columns`); none set where they are every
column. They are called on the pieces just before `one`, `join::read` and `write.rs` build
their node, not inlined, so that no finished `Node` sits as a local in a frame under every
level of subqueries. `exec.rs`: `Fetch`, a table and, where its block names some columns, a
`Chosen` (`Arc`) and their places, made once a read opens (a join's once a run, on each
`View`): `get` and `rows` read through `Tx::get_of` and `Tx::rows_of` and place each value at
its column's place in a row of the table's width, NULL at the others, which no expression
names; `scan`, `read_index`, `read_merged`, `read_skipped` and `read_sorted` read through it,
and a skip's hops read their first column alone. `exec/join.rs`: each stream reads through its
step's `Fetch`; a held, kept or keyed row holds the columns read alone (`held_row`,
`place_held`, and `held_at`, a key's column's place in it), so that `held_bytes` counts them.
`plan/choose.rs`: `NAMED_BYTES` (32), and a held row priced at `Numbers::row_bytes`, which
`join::read` sets from the columns the join names of each table (`block::row_bytes`:
`ROW_BYTES` times their share, no fewer than `NAMED_BYTES`), `ROW_BYTES` for a source the
numbers were not gathered for. `explain.rs`: `columns: id, name` (or `none`) under a read that
leaves a column out, after its index lines and before its filter, a held step's and a lookup's
too, and a write's.

Choices the build made:

- **The list is the finished read's**, every filter that can run on the source among it, so
  that a fallback, a second list, a skip's or a hop's give-up reads what it needs; section 13's
  list made before the pick (outside the source's own conjuncts) is taken where the estimate
  needs it: a held row's bytes, from the join's conjuncts, outputs, sort keys and grouping.
- **A held row holds the columns read**, those of its own filter among them, so that the run
  holds what the estimate priced (both count the columns the join names); its own filter's
  columns alone could be dropped after the filter.
- **Section 9's answers, section 10's hops and a subquery's edges read whole rows** (`get`), as
  before: correct, and few rows.
- **A row is read whole into the store's entry** (the entry's bytes are read; a value not
  chosen is passed over, a large one's record not read), and a large value chosen is read for
  every row a scan reads, before the filter.

What it moved: no plan or row of the suite before the `columns:` line (the oracles and every
test pass with the lists on, sections 13's holds and `NAMED_BYTES` included, no join of the
suite near `HOLD_BYTES`); **the `columns:` line moves 27 Rust tests that pin `EXPLAIN` text**
(`estimates.rs` 1, `explain.rs` 10, `from.rs` 1, `in_order.rs` 4, `ordered.rs` 1, `proofs.rs`
8, `sub_joins.rs` 1, and the `sqltest` of `explain/`) **and 173 lines of 8 files of
`sqltests/explain/`** (`subqueries` 45, `joins` 32, `single` 31, `estimates` 18, `union` 15,
`subjoins` 15, `groups` 11, `writes` 6): blessed, every changed line an added `columns:` line,
none removed, no `@columns` line touched. Put to the user before they are blessed.

**The user's decision** (1 December 2026): keep the `columns:` line, bless `sqltests/explain/`
and the 26 Rust tests, and go on to step 13, weighing there whether a read of an index alone
should leave out `columns:` where its `rows:` line says the same. Blessed as listed: the 173
lines, and in the Rust tests only added `columns:` lines, but for three that the line shifted:
`in_order.rs`'s two plans read by line number (`lines[10..12]`, `lines[11]` and `lines[16]`),
`from.rs`'s two `contains` cuts across a scan's lines, and `explain.rs`'s
`an_alias_captured_through_levels`, whose written text of twelve levels each with a `columns:`
line is bounded by 5 times the statement's length, not 4 (4,780 bytes for 1,085: still of the
statement's order). The suite passes (1,454), and every shape but the known one on 448 KiB.

Tests: `new_reads.rs`: `the_columns_a_block_names` (each list: an index's conjunct left out,
a `LIKE` kept in, every column, `count(*)` none, a sort key, a join's two tables, an `UPDATE`'s
assigned values, a `DELETE` an index answers (none) and one it does not; every column with the
read off; a large value no expression names never read, `tables::loaded`),
`named_columns_give_the_references_rows` (queries alone and joined, a correlated item capturing
a column nothing else names under groupings by hops forced, `DISTINCT`, `EXISTS`, large values,
and `UPDATE`s and `DELETE`s, against `NewReads::NONE`) and
`a_held_row_priced_by_its_columns_named` (`choose::HOLD_LIMIT`, the estimate's bound set for the
test: 2 of 3 columns held between the two prices, held with `named_bytes` on and read for each
outer row with it off; one of ten at `NAMED_BYTES`, on each side of it). Every shape but the
known one passes on 448 KiB.

**Step 13: an index read alone** (1 December 2026, while part A ran), section 14. `plan.rs`:
`Alone` (the index, `first`: its first column from each entry, `fixed`: how many of its first
columns each range holds to one value, and their places), held on the source's `As` beside the
columns named (`As::alone`, `set_alone`), so that every read of the source through that index
takes it and any other (a fallback through another index, a scan) reads rows. `plan/index.rs`:
`alone(table, index, ranges, named)`, the one predicate: each column named is one of the index's
first columns every range holds to one value of its type or NULL, of a type whose equal values are
the same (not TEXT, or TEXT in `binary`), or the first column where `Table::entry_value`; a made
read's ranges, made when it opens, its first column alone. `read_alone_rows`: the share of slots
whose rows are read all the same, one value's share where the first column from the entries is
INTEGER or REAL and may be NULL. `plan/block.rs`: `name_one`, `name_join` and `name_write` set it
from the list section 13 makes (`set_on`), where `NewReads::alone`; `outside`, the columns a
block's one source's tail names, given to `conditions::picked` (beside `facts`), `by_cost`'s `Of`
and `numbers::Among`, where `numbers::pick` prices each candidate alone that gives `outside` and
the columns of the conjuncts it leaves: `choose::alone_saving`, its rows by id (no more than the
table) but the share read all the same; the block's estimate takes the same saving once the read
is named (`alone_saved`). `plan/order.rs`: `alone_in_order`, the order with no `LIMIT`: an index
read alone that holds the keys under the columns its ranges fix, read in its order or its reverse,
its keys dropped, so that nothing sorts; in a scan's place, an index read whole that holds them
(`for_the_order`) where no slot's row can be read; not under `Block::ordered`. `exec.rs`: `Fetch`
carries the read alone (`alone(index)`, `entry_row`: a row of the table's width, the fixed columns
from the range, the first from the entry, the row read by id where the range holds no such value or
the entry gives none); `read_index` hands a read alone to `read_alone` (not inlined): entries in
the index's order or its reverse, else gathered and sorted by id. `exec/join.rs`: `ids` hands one
to `Loops::alone` (the rows made and sorted, a `Stream::Made`), and `InOrder` reads entries
(`row_of`). `exec/group.rs` and `exec.rs`: sections 9, 10 and 12 take the entry's value: an end
with no filter, no points before its column, no row shown and an exact value; a hop of one key,
the index's first column, no row shown, no column named but the key and the ends'; a skip's hop.
`explain.rs`: `rows: none read`, or `rows: a, b from the index`, in place of the `columns:` line
(the user's suggestion at step 12).

Choices the build made:

- **The read alone is held on `As`, not in `Access` and `Looking`** as section 17 has it: one
  place every read of the source finds through its `Fetch`, no `Debug` form moved, and a fallback
  through another index reads rows by itself. A fallback through the same index reads it alone, its
  filter's columns among those the predicate was given.
- **A read priced alone whose fallback's filter names a column the index does not give** is
  planned reading rows (the price was the guess's): no assertion ties the two.
- **The order with no `LIMIT` is not weighed**: an index's own ranges read alone cost no more than
  sorted, and a scan's place is taken only where no slot's row can be read.
- **Not a candidate of its own**: a read alone is the way a candidate is read, so every candidate
  `Pick::Nth` forces is read alone where the index gives every column named.

Left, not built (the user's to decide; entered in `docs/remaining_work.md`, section 8, "What
stage 8 leaves"): **a made read's and a lookup's column fixed by their points** (their ranges are
made when they open, so only their first column or none is read alone: a lookup on a TEXT column
in `binary` reads its rows); **a read alone priced in a join and in a write** (read alone, but
`Problem` and a write's pick price their rows by id); **an index read whole alone in a scan's
place where a slot's row may be read**, with section 14's by-id budget for a column found mostly
NULL (sorted as before). For gate 2: `merged::read` and the skip weigh against a single read
priced with its rows by id, so that a merged read can beat a single read that would run alone.
- **Ties under keys read alone show in no row**: every column named is the index's, so rows of
  equal keys are equal in each; section 16's first exception does not arise. It is withheld under
  `Block::ordered` all the same, as the plan says.
- **A read in an index's order with a budget counts its rows given against it** read alone too, as
  if each were read by id: it gives up no later than before.

What it moved, put to the user before anything is blessed (bless run into a copy, restored):

- **Text only**: 18 lines of 7 files of `sqltests/explain/` (`single`, `groups`, `estimates`,
  `subjoins`, `subqueries`, `union`, `writes`), each `columns: x` become `rows: x from the index` or
  `columns: none` become `rows: none read`; and the same lines in 6 Rust tests:
  `explain::names_hold_no_line_break`, `explain::subqueries`,
  `in_order::a_compounds_tail_carried_into_its_arms`, `proofs::a_union_proved_a_union_all`,
  `proofs::sort_keys_that_order_nothing`, `proofs::what_a_subquerys_holder_does_not_read`.
- **Numbers only**: `estimates::compounds` (`SELECT id FROM p WHERE id = 1 UNION ALL SELECT
  count(*) FROM q`, cost 16.1 to 12.1, `p`'s row by id gone; no script's `estimate:` line moves:
  the one `rows:` line of `estimates.sqltest` is a `DELETE`'s, whose read is not priced alone);
  and 10 tests that count rows read by id, each fewer, the same rows: `conditions::a_having_on_a_key` (2 to 0),
  `conditions::conditions_on_one_column_are_met` (2 to 0), `correlated::the_openings_select_item`
  (60 to 0), `held::the_budget` (9 to 0),
  `in_order::a_grouping_in_order_stops_before_the_next_groups_arguments` (1 to 0),
  `limit::the_read_stops_at_the_rows_wanted` (3 to 0), `ordered::a_filters_runs_and_the_lesser_budget`
  (615 to 15), `reads::a_walk_bounded_by_its_ids` (1 to 0),
  `sub_picking::the_rule_of_the_set_at_its_edge` (1 to 0),
  `sub_picking::the_rule_of_the_set_priced_by_its_search` (218 to 200); and past their first
  line two of the text-only tests count fewer too: `in_order::a_compounds_tail_carried_into_its_arms`
  (6 to 0, twice) and `proofs::what_a_subquerys_holder_does_not_read` (an `EXISTS` of a
  `DISTINCT`, 2 rows to 1: the user's key read alone). Every mismatch past the first, by a run
  with the asserts made to report and go on, is one of these. Of the twelve, the count is the
  point in seven (what the read reads: `held::the_budget`, `limit::the_read_stops_at_the_rows_wanted`,
  `reads::a_walk_bounded_by_its_ids`, `conditions::conditions_on_one_column_are_met`,
  `in_order::a_compounds_tail_carried_into_its_arms`,
  `ordered::a_filters_runs_and_the_lesser_budget` and
  `in_order::a_grouping_in_order_stops_before_the_next_groups_arguments`), which at 0 would
  measure nothing: a `note` counter of entries read alone, or those queries kept reading rows,
  put to the user; incidental in the other five.
- **A different index, order or read**: none.

Tests: `new_reads.rs`: `an_index_read_alone` (each form against the reference, its line, and no
row read by id or walked but the lowest INTEGER's; `nocase` and a column no range fixes read rows;
a `DELETE` its ranges answer reads none; the read off), `an_index_alone_in_its_order` (forwards,
backwards, the key read whole in a scan's place; sorted where a slot's row could be read or a
column named is not the index's), `a_read_alone_costs` (the saving by hand), and
`ends_hops_and_skips_take_an_entrys_value` (the margin off: rows by id only for slots of all
zeros). Owed to step 15: `oracle`'s reads alone forced, `order_oracle` under keys, `write_oracle`'s
`DELETE` that reads no row, `explain_round` and script files. Every shape but the known one passes
on 448 KiB; clippy and fmt clean.

**The user's decision** (1 December 2026): the seven tests whose count is the point split. Four
keep reading rows: `reads::a_walk_bounded_by_its_ids` (`a` named beside `id`),
`held::the_budget` (`f` beside `k` where nothing else names it),
`limit::the_read_stops_at_the_rows_wanted` (`a` beside `id` in the two `id >= 10 LIMIT 3`
checks) and `in_order::a_grouping_in_order_stops_before_the_next_groups_arguments`
(`alone: false` beside `hops: false`), each with its counts as before. Three take a counter of
their own, `exec::note::entry` and `note::entries()` (`cfg(test)`), an entry of an index read
alone made a row, counted in `Fetch::entry_row`, apart from the rows read by id and walked:
`conditions::conditions_on_one_column_are_met` (through the key, its points' entries alone, no
row; through another index, its rows by id as before), `in_order::a_compounds_tail_carried_into_
its_arms` (three entries of each arm, no row) and `ordered::a_filters_runs_and_the_lesser_budget`
(`c` still 15, 403 and 0 rows by id; `d`'s subquery 600, 3 and 600 entries). The rest blessed as
listed: the 18 script lines, the six tests' `rows:` lines, `estimates::compounds` (no row by id in
its sum) and the five other counts. The suite passes (1,458), clippy and fmt clean, every shape
but the known one on 448 KiB.

**Step 14, the build: lookups batched** (1 December 2026, while part A ran), section 7.
`plan.rs`: `Looking::batch`, its `Debug` form written by hand and leaving it out where it is off.
`plan/choose.rs`: `BATCH_LENGTH` (300,000), `BATCH_FIRST` (16), `BATCH_ROWS` (1,024) and
`BATCH_IDS` (16,384), each to start; `Problem::outer_rows`. `plan/join.rs`: `batch_first`, one
pass once the steps, their fills and their reads alone are made, the first lookup of a join with
no `keys_held` that is eligible and worth it (a short table's lookup before a long one's does not
bar it): its ids sorted (no chain's link), not kept, not read alone, in no group
that starts before it and at the start of none that goes past it; with the margin on, where its
table's length (the join's numbers, no new read) is `BATCH_LENGTH` and the outer rows expected
`BATCH_FIRST`, with `NewReads::batch_length`; with it off wherever eligible. `explain.rs`: a
`batched` line under the lookup's index. `exec/join.rs`: `Batch` on `Loops`, boxed; `run` split in
two, `run` (an error met ahead of the batched step while rows are gathered is kept, and the rows
gathered served first: `frames(each, true)`) and `frames`, the loop, which gathers the joined row
in hand where it reaches the step (`gather_outer`: its bytes counted against `Loops::left`; the
row in hand always taken; the batch made where it is full or past the budget), and serves the
batch's rows one by one, a row ending where the frames fall back to the depth the serving began at
(`serving_at`, `serve_next`). `make_batch` (not inlined): each row's outcome in order (`outcome`:
its group's `before`, its values known from the row, its ranges, their ids sorted; or NULLs, none,
a scan), the first that fails ending the batch, its error raised once the rows before it are served
and before any met ahead; then every id of the batch once, in row id order, through `sorted` (by id
or a walk, as `by_id` says), as many rows kept as the budget holds; the next batch twice as large,
up to `BATCH_ROWS`, while this one's ids were fewer than `BATCH_IDS`. `serve_next`: the row as it
was gathered, its group's flag cleared, its rows a `Stream::Made` of those read (its own ids,
sorted, a row two outer rows share given to both) where every one was kept, else its own ids read
as any lookup's are; a scan by `scan_held` or `scan_of`, as before; its NULLs; once the batch is
served its bytes given back and the error kept raised. Not under the one-row budget.

Choices the build made:

- **The whole joined row is gathered**, not its columns before the step: the steps' columns are in
  the order written, not the loops'.
- **A lookup kept by its values is never batched**, where the plan has it kept (section 7 bars only
  those of `values <= KEPT_LOOKUPS`): the plan does not say which kept lookup mostly misses, and
  gate 1 decides `KEPT_FROM`. Entered in `docs/remaining_work.md`.
- **A read error of the batch's rows** (the store's, or `Malformed`) is raised where it is met, not
  kept for its outer row: it is no error of the statement's own.
- **The estimate is unchanged**, as section 7 says: it already prices rows by id in id order.
- **A row subquery read ahead** is safe as it stands: `Runner::row` finds its last run by the
  captured values it was run for, so a batch's runs for later rows do not answer an earlier one.
- **Its bytes come off `Loops::left` before a later step first holds its table**, so near the
  budget a later table may be read again for each outer row (`Again`) for the whole statement.

For gate 2 (entered in `docs/remaining_work.md`): `BATCH_ROWS` has no knob, so part B measures
1,024 alone and the gate can keep it or not, not move it (a knob added after step 15, below); and `index::read_alone_rows` prices a
NULL's share of rows by id on any range of a nullable INTEGER or REAL first column, where the
planner's ranges never hold a NULL slot they do not fix (a bound starts past NULL, and `IS NULL`
is a point): section 14's NULL share prices nothing real.

What it moved: nothing. No table of the suite reaches `BATCH_LENGTH`, and every test that forces
the margin off now batches, the same rows.

Tests: `join_oracle`'s seventh check counts the plans batched (90 of its runs) and asserts some;
`new_reads.rs`: `lookups_batched_give_todays_rows` (300 orders, their users 1 to 30 in turn: 16 and
then 30 rows by id four times, against 300 unbatched; a `LEFT JOIN` with a conjunct of the outer
table alone, a value known from the outer row, a budget of 2,000 bytes; the reference's rows),
`a_batch_reads_ahead_and_fails_nothing_that_runs` (`LIMIT 1` with no sort key, `EXISTS` and a
scalar subquery over rows that fail later in a conjunct of the table before, in the lookup's value
and in a `LEFT JOIN`'s outer conjunct: the reference's rows, no error; where the loops reach the
row, the reference's error) and `a_lookup_batched_past_its_length` (each side of `BATCH_LENGTH` and
`BATCH_FIRST`, the heuristic off, the read off, a kept lookup),
`the_first_lookup_worth_batching` (of two lookups, the first worth it, either one) and
`a_batch_row_served_by_a_scan` (a value that fails gives a scan, held and tried, its conjunct
failing as the reference's); `depth`: "new reads: a batched
lookup nested", 15 deep, passes on 448 KiB, as every shape but the known one.

**Part B** (`sql_costs_part_eight_b` in `tests/costs.rs`, section 19's list: the batch at
`o_id` and `o_rand`, 1 and 100 rows a lookup, as chosen and looked up batched and not; hops at 5,
1,000 and 100,000 groups; an `OR` each arm 1 in 10 to 1 in 10,000; an `AND` independent and going
together; a skip past 5, 1,000 and 100,000 values; an index alone, a tenth and all, with NULLs, in
order; a large value nothing names, read and held, and one column of eleven held past
524,288 rows, `NAMED_BYTES`'s edge), the batches at 100,000, 300,000 (`BATCH_LENGTH`), 1,000,000
and 3,000,000 rows and the rest at 100,000 and 1,000,000, written and run here at 20,000 and
100,000 rows; held
until part A ends and gate 1 is decided, since it would share the laptop server with A and its
batches depend on what gate 1 does with kept lookups.

**The user's word on part B** (1 December 2026, going on to step 15 while part A ran): before
part B runs, after gate 1, consider a test-only knob for the batch's size, so that B measures
`BATCH_ROWS` as section 19 asks (today it can measure 1,024 alone); and, if gate 1 keeps `kept`
on, batch a kept lookup whose values pass `KEPT_LOOKUPS` (the first gap entered for gate 2),
as section 7 has it.

**Step 15: the stack and the deliberate breaks** (1 December 2026, while part A ran), section
17's stack and the tests section 18 owed from steps 2 to 14.

Tests:

- **`group_oracle`**: `counts_ends_and_hops_give_what_the_map_gives`, statements of
  `random_query`'s drawn by a generator of their own and shaped to sections 9 and 10 (no key;
  keys of an index's first columns; keys after a point of a row's value; one `min` or `max`
  beside a column, now and then under a filter left that drops the rows of one value of
  another column), each forced (the margin off) at three factors, the table's and under the
  one-row budget, against the map on the same table (counts, ends and hops off, the margin off
  too): its rows, in its order. Of 561 statements, 10 answered by counts, 91 by ends and 104
  by hops; 361 turned away and read as the map reads them; 83 ends showing their row, 26 of
  them a `max` with a filter left; 48 with a filter left, 17 over no row, 7 over all NULLs,
  20 in `nocase`. Where the map runs, a forced plan may fail only where the scan fails (a
  fallback's scan can meet a row the map's read never reached).
- **`oracle`**: every statement planned again with the new reads forced, a merged read (440)
  and a skip (234) run at factors 0 and `u64::MAX`, the skip under a budget of one hop, by the
  oracle's rule in the scan's order; and `an_index_read_alone_gives_what_the_scan_gives`, 800
  statements of their own whose outputs and `WHERE` name one index's columns, 294 read alone,
  every one of the eight indexes among them. Section 18 says forced by `Pick::Nth`; they are
  forced by the margin off, since `merged::read` stands aside under `Pick::Nth` (step 10's
  review), with the merged reads and skips off in the test of reads alone, so that the pick's
  index is the one read.
- **`order_oracle`**: `an_index_read_alone_under_keys_gives_the_scans_rows`, 600 statements of
  their own, 185 read alone, 107 of them in the index's order, by the rule of ties.
- **`write_oracle`**: every statement planned again with the new reads forced, its `UPDATE`s
  and `DELETE`s through a merged read (59 and 62) and a skip (52 and 37) at factors 0 and
  `u64::MAX`; and `a_delete_through_an_index_alone_reads_no_row`, 300 `DELETE`s of their own,
  156 naming no column: no row read by id or walked, an entry for each row deleted.
- **`sub_oracle`**: its share planned with every candidate made a join, planned again with the
  loops as written and the new reads forced: 9 plans made a subquery a join and held a table
  keyed.
- **`explain`**: `the_new_reads_lines`, each new line: a count from an index's length and its
  ranges, the first and the last of a range, an end's budget, a quantified comparison's
  edges, the hops and their budget on trial, `any of:`, `all of:`, a skip on trial and its
  budget, `batched`, `kept by:`, `keyed by:`, and in an `EXPLAIN ESTIMATE` `held and keyed`
  and `looked up for`.
- **`explain_round`**: nothing added. No new line writes an expression in a new way:
  `keyed by:` and `kept by:` write their equalities and values through the writer it holds,
  the new lines' ranges through the range writer; `support::check_text` reads the indexes of
  the `from:` and hops lines (steps 7 and 8).
- **Script files**, in the folders there are: `select/aggregates.sqltest`
  (`counts-and-ends-from-an-index`), `select/group-by.sqltest` (`a-grouping-by-hops`, a table of
  2,000 rows made by `INSERT ... SELECT` over a cross join), `index/reads.sqltest`, new
  (`several-indexes`, `past-a-first-column`, `an-index-alone`), `joins/inner.sqltest`
  (`a-held-table-keyed`, `a-value-from-the-outer-row`, `repeated-outer-values`),
  `subqueries/quantified.sqltest` (`edges-from-an-index`) and `subqueries/joins.sqltest`
  (`a-value-from-a-subquery`); their plans as chosen pinned in `explain/groups`, `single`,
  `joins` and `subqueries`, blessed and read line by line. Their rows were worked apart: by
  SQLite 3.50.4 where its rules are ours, by hand for `ALL` and `ANY` and the row a tied
  extreme shows. As chosen on a script's tables, some reads show only in part or not at all:
  the hops are on trial (2,000 rows, not analysed) and give up after a group or two onto the
  map; groups after a point are read in their keys' order (stage 7) and a key in `nocase` by
  the map; a batch (300,000 rows), a lookup kept (on tables this short a table held and keyed
  costs less) and a correlated `IN` made a join (the rule) do not show. `explain`'s test and
  the oracles hold them forced.

Found on the way: **`a_key_gives_the_rows_every_held_row_gives`'s budgets were of every
column of `q`**; since step 12 a held row holds only the columns named, so "one byte short of
the key" was not short. Its budgets are now made of the columns each statement holds, and
`exec::note::key_dropped` (`keys_dropped()`, `cfg(test)`, counted where a key is dropped)
asserts the key made at the whole budget and dropped one byte short.

The deliberate breaks, each applied alone, the tests named run, and undone (the tree
fingerprinted before and after):

| Break | Failed |
| --- | --- |
| The key's ties not by place (matches out of held order) | `join_oracle` keyed, `a_key_gives_the_rows_every_held_row_gives` |
| A NULL key kept (the key then dropped, every held row tried: the same rows) | `a_key_gives_the_rows_every_held_row_gives`, by the keys-dropped counter |
| A key taken across `By::Numbers` | `which_equalities_key_a_held_table`, `sqltest::explain` (`explain/joins`' `q.r = p.k`) |
| A failing key value raised, not every held row tried | `join_oracle` keyed |
| A lookup's failing value let out of the filter | `a_value_that_fails` |
| A kept lookup's key without its later values | `join_oracle`, both checks |
| A batch's rows given in id order | `join_oracle` keyed, `lookups_batched_give_todays_rows` |
| An error met ahead of the batch raised at once, in `run` and in `make_batch` | `a_batch_reads_ahead_and_fails_nothing_that_runs`, each |
| A count taken with a filter (a `LIKE`) left | `aggregates_answered_from_an_index_give_the_maps` and `_explained`, `group_oracle` |
| `count(c)` counting its NULLs (its range not past them: section 9's subtraction is the other design's) | `aggregates_answered_from_an_index_give_the_maps`, `group_oracle`, `sqltest::select` |
| `max` shown from the last slot | `aggregates_answered_from_an_index_give_the_maps`, `group_oracle`, `sqltest::select` |
| An end showing a row from an index with a column after it | none at first: `select/aggregates`' `min(c), id` and `max(c), id` over `e_ca (c, a)` added, and `group_oracle`'s share of one `min` or `max` beside a column, each of which fails |
| An all-NULL group showing NULLs, not its first row by id | `aggregates_answered_from_an_index_give_the_maps`, `sqltest::select` |
| A `max` with a filter left showing a tied row the filter drops | `sqltest::select` (the new `max(a), id ... WHERE r > 1.0`); `group_oracle` once its share had a filter that drops the rows of one value |
| `count(*)` beside a bare column answered from an index | `aggregates_answered_from_an_index_give_the_maps`, `group_oracle`, `sqltest::select` |
| A quantified comparison's edges read past a `LIMIT` | `a_quantified_comparisons_edges_from_an_index` |
| Hops showing the first slot on an index with a column after the keys | `groups_by_hops_give_the_maps`, `group_oracle` |
| `min` not passing the NULLs | `aggregates_answered_from_an_index_give_the_maps`, `group_oracle`, `sqltest::select` |
| An `OR`'s ids keeping their twins | `several_indexes_give_the_scans_rows`, `writes_through_several_indexes`, `oracle`, `write_oracle`, `sqltest::index` |
| A skip that passes over the NULL value | `skips_give_the_scans_rows` and three more of `new_reads`, `oracle`, `write_oracle` |
| An all-zeros prefix on INTEGER or REAL read as a value | three of `tables`' `indexes`, five of `new_reads`, `order_oracle`'s reads alone |
| A write's sort key's column left out of those it reads | `write_model`, `write_oracle`, `sqltest::writes` |
| A column named only by a subquery's captured value left out | `named_columns_give_the_references_rows`, `an_index_read_alone`, `sub_oracle` and `subjoin_oracle` (two each), `sqltest::subqueries` and `explain` |

The stack: every shape of `depth` but the known one passes on 448 KiB. Probed past
`SQL_DEPTH_NEST`: several indexes, a skip and a batched lookup pass at 16 levels, past which
the parser refuses the statement ("expression is nested too deeply"); a keyed hold and a
lookup's known value reach 8, the deepest of their form the parser takes; a grouping by hops
11 (12 overflow, as the map's do: step 8). Nothing else overflows.

For step 16's `.claude/rules/`: `exec::note::key_dropped`; `index/reads.sqltest` and the cases
above in `.claude/rules/sqltest.md`'s list of files (`docs/sqltest.md`'s row for `index/` names
it already).

The suite passes (1,468 lib tests), clippy and fmt clean.

**After step 15: the batch's size, and step 11's rules file** (1 December 2026, while part A
ran), the user's word: build the knob and wire its sweep into part B, finish what step 11 left
of `tables`' documents, and leave step 16 until gates 1 and 2 have set the defaults and
numbers it describes. `plan/choose.rs`: `batch_rows()`, `BATCH_ROWS` or, under `cfg(test)`,
the number `BATCH_ROWS_AT` sets for the thread (as `order::EXPECTED_AT` sets
`EXPECTED_TIMES` for part six); `exec/join.rs` grows a batch to it, its first no larger.
`tests/costs.rs`: `WaySix::batch_rows`, set around each run; part B's batched statements
measured looked up and batched at each size of `SQL_COSTS_BATCH_ROWS` (default 64, 256, 4,096
and 16,384; `none` for none) beside `BATCH_ROWS`. `new_reads.rs`:
`a_batch_of_the_size_a_test_sets` (300 orders: 16 rows a batch, 300 rows by id; 32, 284). Run
here at 20,000 rows, not analysed: outer rows at random, 1 a lookup, 388,000 rows walked at
64 a batch, 323,000 at 1,024 and 256,000 at 16,384; 100 a lookup, 3,060,000 at 64 (twice the
unbatched 1,640,000) and 1,610,000 at 256 and past, where `BATCH_IDS` stops the batch growing
(entered in `docs/remaining_work.md` for gate 2). Breaks 7 and 8 run again: each fails as
before, and break 7 the new test too. `.claude/rules/tables.md`: step 11's calls (its status,
`tables.rs`, `value.rs`, `store.rs`, `handle.rs`, `index.rs` and the tests);
`docs/client/tables.md` had them already. The suite passes (1,469 lib tests), clippy and fmt
clean, every shape of `depth` but the known one on 448 KiB.

**Part A stopped and restarted** (2 December 2026, the user's word: cap and restart). At
1,000,000 rows not analysed, the 20th case, "lookup or keyed, 1000000 outer rows, 100 a row",
was on course for some 16 hours a looked-up way, perhaps four ways, and the analysed pass would
have run it again: with 100,000 outer rows the lookups had walked 8.7 and 9.3 billion rows (1.5
to 1.7 hours each) against 12 million for the keyed hold, and their estimates (94 and 103
million) were about 90 times short, so the budget of 3e9 estimated rows walked did not stop
them. The run was stopped there (00:02), its file kept with a line saying so. `tests/costs.rs`:
`SQL_COSTS_SKIP`, texts a case's label holds (split by `|`): that case's ways are planned and
shown with their estimates and reads, not run. The same change was made to the server's copy
alone, which is the tree part A began on (before steps 7 to 15), so that the rest measures what
the first run measured. `~/db_work/eight-a-rest.sh`, its output in
`~/db_work/results/sql_costs_eight_a_rest.txt`: the lookups at 1,000,000 rows not analysed
planned only (the stopped case's plans; the others' runs are in the first file), values and
kept at 1,000,000 rows not analysed, the four groups at 1,000,000 rows analysed with the one
case planned only, then part four and rule 14 as before.

**The cap and one run a plan** (2 December 2026, the user's word: add and restart). Of the
first run's 7.8 hours measured, 3.2 went on the two lookups above and 1.75 on the `LIKE`'s
stem at 10,000 outer rows, whose four ways are one plan. `exec.rs`: `note::stop_at`, a deadline
for the thread under `cfg(test)`, the clock read every 64 rows read by id or walked, entries
read alone and subqueries' runs, past it a panic with `note::Stopped`. `tests/costs.rs`
(`measure_six_within`, so parts six to eight alike): a way is stopped once it has run
`SQL_COSTS_CAP` times the fastest way before it (default 10, `none` for none; never before the
cutoff), its line "stopped past N rows walked, xM and more", the panic caught and its message
kept quiet; a way whose plan (its `Debug` form, with the factor and the batch) is one an earlier
way ran is not run, its line "the same plan as" that way. Run here at 1,000 rows with a cap of 3
and on the server's copy the same; on the first run's numbers the two would have made its 7.8
hours about 1.4. The rest was stopped again (00:23, its output kept as
`sql_costs_eight_a_rest_stopped.txt`) and restarted with both (00:28), the server's copy
patched as before (`exec.rs` without `note::entry`, which it does not have).

**A limit first, and the estimate out of the same plan** (2 December 2026, the user's word:
fix and restart). The cap counted from the ways run before it, and `chosen` is run first: at
part four's 100,000 users and 10,000,000 orders, "IN, many values, oi" ran `chosen`'s lookup
uncapped (18.8 billion rows walked, about 2.7 hours, 845 times the set's 22 million), and `plan
off` ran it again, its plan the same but its estimate (in the `Debug` form) not, its cap ten
times `chosen`'s. `tests/costs.rs`: until a way of the case has finished, each is run within a
limit, the cutoff (a second at least), doubled after a round of the ways in which none
finished; once one has, the rest within the cap, and a way stopped past the limit run again
within the cap where the cap is past it (`rounds_six`, `fastest_six`), `chosen` stopped printing
"NOT THE FASTEST: chosen stopped past xN"; the same-plan check leaves out the estimate's note
(`without_notes`, which the executor never reads); `SQL_COSTS_FROM`, the case to start from,
the cases before it neither planned nor shown; `SQL_COSTS_RATIOS` for part eight's part four
(default `10,100`). Run here at 1,000 users with the limit's floor lowered to 300 µs for the
check (`chosen` stopped past ten times the set; `plan off` the same plan as `chosen`) and
restored. The rest (`sql_costs_eight_a_rest.txt`) was stopped at 10:19 in "NOT IN, many
values, oi" at 10,000,000 orders, 40 of that size's 60 cases done, and restarted at 10:29 from
that case (`~/db_work/eight-a-rest2.sh`, its output in `sql_costs_eight_a_rest2.txt`), then
rule 14 at 100,000 rows.

**Part A's results** (ended 11:39, 2 December 2026; the three files above, the first before
the cap and one run a plan). Against each section's switch off, over every case both ran:

Part A ran the server's tree as it was before steps 7 to 15: no lookup was batched.

- **Section 4, the key:** faster than `keys off` by more than a tenth in 92 of 430 cases (up to
  1,467 times; the no-index joins 17 to 1,467 times), slower in none. `keys over lookups off`
  differs by 1.13 times in two cases (a third, 1.84, is four runs of one plan at 1,000,000 rows,
  run once each: noise), so its heuristic is barely tested. The prices: a key's comparison made
  0.013 to 0.115 rows walked and probed 0.016 to 0.151 (INTEGER low, TEXT high, both growing with
  the key), `KEY` 0.1.
- **Lookups against the keyed hold:** where `lookup or keyed` took the lookup, its no-index twin's
  keyed hold was faster in nine cases: 3.6 and 4.6 times at 100,000 rows analysed, 3.6 and 22.8
  not analysed; 6.9 and 60.6 at 1,000,000 analysed, 5.2, 55 and 343 not analysed. In five of
  them (3.6, 4.6, 22.8, 60.6, 343) `plan off`'s estimate passes the twin's: the lookup was kept
  by values guessed a tenth of the outer rows (gate 1 item (b); `o.v1`'s values are all
  distinct), its estimate some ten times short. In the other four the lookup's rows were priced
  short: 10 a value guessed where there are 100, and at 1,000,000 rows a row by id at random
  read some 1,000 rows walked where 64 are priced (the store past its cache: section 7's
  batches, gate 2).
- **Section 5, the values:** an expression and a correlated scalar subquery as a lookup's value
  faster than `values off` by 15 to 2,275 times in 20 of 44 cases, slower in none. A `LIKE`'s
  stem was never looked up: its sixteenth's share kept the hold (9.5 to 984 million rows walked
  at 100,000 rows), every way the one plan, so the stem's lookup is not measured. `scan held off`
  never differed (no case's lookup came to a scan): not measured.
- **Section 6, kept:** measured at 1,000,000 rows alone (at 100,000 rows every way of the kept
  group is a keyed hold of `t`). There the lookup is kept in every case, both passes, on values
  guessed a tenth of the outer rows (`o1000000` has no statistics), and is faster than `kept off`
  by 1.6, 5 and past 10 times at 2, 10 and 1,000 a value, slower in none (1 a value: within a
  tenth, run once each). But a value's repeats are side by side in these tables, and `kept off`
  drops the last key too (`Looking::last` is `new_reads.kept`), so A does not tell the rows kept
  by their values from the last key alone; `KEPT_FROM` was never tested (the guess passed it in
  every case). The price `KEPT`: 1.02 rows walked an answer at 100,000 rows and 0.72 at
  1,000,000, the joined row and the count included (an upper bound), against 0.5.
- **Stage 6's rule (part four, 233 cases at four sizes):** the rule within a tenth of the
  fastest in 205, the estimate (`Weigh::Chosen`) in 181, `set (Always)` in 122; the rule's
  losses past 1.5 times are the "many values, oi" statements whole (`EXISTS`, `NOT EXISTS`,
  `IN`, `NOT IN`, `count`) and `NOT EXISTS ... LIMIT 10`, 1.7 to 845 times, each won by the
  keyed set (unkeyed, the set lost in most of them), and one the other way, "IN, many values,
  oi, LIMIT 10" at 1,000 users and 100,000 orders, where the rule made the set and the runs won
  by 1.51 times; `set (Always)` loses up to 25,635 times (one outer row, `LIMIT`, few values),
  and in "EXISTS / NOT EXISTS, few values, oi" 3.5 to 4.2 times. The estimate's losses (up to
  7,583 times, "EXISTS, few values, o") price every outer row a run (100,000 runs, 1e11 rows
  walked, against 0.1 million) where the answers kept by their values make few: not gate 1
  item (a), whose sets' estimates were near their times.
- **Rule 14 (144 cases, 100,000 rows):** the rule within a tenth in 138, `keys off` and `plan
  off` 104. The select item (24 scalar cases): never beaten, but in 20 of them every way is one
  plan, `docs/sql-rule14-items-plan.md`'s own case among them (6.7 and 7.0 million rows walked,
  its join made by no way), so A does not decide that plan. A conjunct's loss: `NOT EXISTS,
  keys s, by q, LIMIT 1`, 33 million rows walked as in part seven B, now 782 times the keyed set
  (`runs expected off`, 43,000, where it was 3.15 times before the key).

**Gate 1, the user's decisions** (2 December 2026):

- **Sections 4, 5 and 6 on by default.** `KEY` 0.1, `KEPT` 0.5 and `KEPT_FROM` 2 as they are.
- **Gate 1 item (b), a lookup kept on values guessed:** known values (statistics; a unique index
  always gives a repeat of 1, under `KEPT_FROM`) are required both to price a lookup kept and to
  set `Looking::kept`; `Looking::last` stays on for a lookup not batched. Kept on a guess, a
  lookup would never be batched (`batch_first` passes over a kept one), part B's `o_rand` and
  item 8's four cases among them, while A's wins on `r2`, `r10` and `r1000` came from the last
  key (their repeats side by side, `r2` and `r10` past `KEPT_LOOKUPS` at 1,000,000 rows). Where
  part B batches a kept lookup whose analysed values pass `KEPT_LOOKUPS`, `looking.kept` is
  cleared as `looking.batch` is set, so that `EXPLAIN` shows no `kept by:` line the executor
  does not read.
- **Part B gains two cases:** an outer column whose repeats are not side by side, indexed and
  analysed (`i % values`), measuring kept, the last key alone and neither, and `KEPT_FROM`; and
  a `LIKE` stem's lookup forced, beside a broad pattern and one with no stem, so that gate 2
  decides the stem's share seeing its worst case, and `hold_scan` is run.
- **Gate 1 item (a)**, a set's distinct columns guessed a tenth: entered in
  `docs/remaining_work.md`. **Item 8**, rows by id at random past the store's cache at
  1,000,000 rows: for gate 2.
- **Stage 6's rule widened, after a plans-only check over part four** against A's timings,
  before it is adopted: where an index answers the correlation, an `EXISTS` and a `NOT EXISTS`
  are weighed by the heuristics plan's section 8 (a) as an `IN`, a `NOT IN` and an aggregate
  are, with the set priced keyed, but check (3) still holds for them (their outer columns a key
  or past `many_values`, an `EXISTS` under a `LIMIT` with no sort key runs), so that "few
  values, oi" does not flip. "NOT EXISTS ... LIMIT 10" is not a case that must flip: `runs_for`
  takes 20 outer rows (`10 / 0.5`), and its no match is `load_four`'s data. "IN, many values,
  oi, LIMIT 10" is watched: `u.g` has no index, so `runs_for` takes some 33,333 outer rows for
  about 33, and priced keyed the set would flip it unless an `IN` under a `LIMIT` with no sort
  key is guarded.
- **`Weigh::Chosen`** stays a test's choice; its runs priced for every outer row, `Runner::answers`
  not priced, entered in `docs/remaining_work.md`.
- **Rule 14's select item** keeps gate 2's rule; **`docs/sql-rule14-items-plan.md`** is left
  unbuilt and entered in `docs/remaining_work.md`.
- **Rule 14's `NOT EXISTS, keys s, by q, LIMIT 1`**, apart from stage 6's rule (`inner_t.q` has
  no index: `Says::Yes`): `takes_with`'s `n >= SET_MAKING * finds` takes `finds` for an
  `EXISTS` alone, a `NOT EXISTS` at 1 (a row it keeps walks the whole inner table), checked to
  flip that case without moving the rest of rule 14, else entered in `docs/remaining_work.md`.

**Gate 1's changes** (2 December 2026):

- **Item (b).** `choose.rs`: `Guess::known_values`, a column's values by a unique index of it
  alone or by statistics, `None` where `Guess::values` would guess them; `kept_cost` (with the
  margin) takes them alone, so a lookup on guessed values is neither priced kept nor kept, its
  last key kept still. Tests that pinned a lookup kept on guessed values now pin the plan the
  defaults give (`new_reads.rs`' `a_kept_lookup_costs` analyses `o`, and checks that guessed it
  is priced as not kept; `a_lookup_batched_past_its_length` batches on guessed values and not on
  analysed ones; `in_order.rs`' three and `numbers.rs`' `explain_is_as_it_was` find no lookup
  kept on these tables not analysed), and three statements of `sqltests/explain/` (`estimates`'
  `a-join`, `joins`' `a-fill` and `inferred-conditions`) are held and keyed where they were looked
  up and kept.
- **Gap 1, a kept lookup batched past its bound.** Built first in `join.rs`' `batch_first`
  (batching a kept lookup whose values pass `KEPT_LOOKUPS`, its `looking.kept` cleared as
  `looking.batch` is set), but the estimate, made before from the costing, still priced it kept
  ("looked up for 2,000 values" on a lookup batched and not kept: the review's). So it is decided
  in the costing: `Problem::kept_cost` does not keep a lookup whose values pass `KEPT_LOOKUPS`
  where it would be batched (its table of `BATCH_LENGTH` rows, `BATCH_FIRST` outer rows, the
  batch and its length on), and `batch_first` batches it as any lookup not kept: the read, the
  estimate and `EXPLAIN` agree, and no `kept by:` line is written. (`new_reads.rs`'
  `a_kept_lookup_past_its_bound_batched`: 2,000 values analysed, batched, no `kept by:`, its
  estimate not kept; 1,000, kept and not batched.) Part B was started on the first form; where
  no other read is in reach the two give the same read, only the estimate differing. The entry in
  `docs/remaining_work.md` is gone.
- **Item 13.** `sub.rs`' `takes_with`: `finds` for an `EXISTS` alone. Rule 14's 144 cases planned
  again here (plans only, `SQL_COSTS_SKIP`) and matched to part A's ways: the case flips to the
  set in both passes (33 million rows walked to 43,000 and 46,000, the fastest), no other moves
  for it; ten `EXISTS ... by q` cases move for item (b) (the set's lookups of `outer_t` had been
  kept on `s0.q`'s values guessed a tenth, estimated 20,310, run 607,554; now the set held and
  keyed, estimated 32,512), and timed here the new plan beats the old by 10.8 to 12.8 times in
  all ten, the fastest in nine and 1.15 times "rule as it was" in the tenth.
- **Item 9.** `NewReads::rule_keyed` (on in `ALL`, off in `NONE`). `sub.rs`' `rule_takes`, with
  it and `keyed`, under no `LIMIT` with no sort key: where an index answers the correlation, an
  aggregate, an `IN` and a `NOT IN` are `Says::Keyed`, and an `EXISTS` and a `NOT EXISTS` so
  too where check (3) (`exists_takes`, cut from `rule_takes`) keeps them, with `many_values`
  besides where their outer columns are no key; `indexed_takes(keyed)` prices the set keyed, a
  run's probe `KEY * log2 S` and its matches `TRY * S / keys`, the read `2 L / n` and the key
  `KEY * S * log2 S / n`, against the run as before (an `EXISTS`'s set no item's factor).
  `widened.rs`' tests pin the rule as it was (`as_it_was()`), and
  `exists_an_index_answers_weighed_keyed` checks the keyed weighing. Part four's 240 cases
  planned again here (plans only) and matched to part A's ways (by reads and the nearest
  estimate, the keyed and unkeyed sets sharing their reads): the "many values, oi" statements
  whole, `EXISTS`, `NOT EXISTS`, `IN`, `NOT IN` and `count`, take the keyed set at every size,
  the fastest of each (at 100,000 users and 1,000,000 orders 22.8, 22.9, 56.6, 56.9 and 73.0
  million rows walked to 1.80, 1.69, 3.23, 3.14 and 2.41; at 10,000,000 orders `IN` 18.8
  billion to 22.2 million); "few values, oi", "IN, many values, oi, LIMIT 10", "NOT EXISTS ...
  LIMIT 10" and the one outer row keep their plans; no other plan moves (the other differences
  are estimates alone, from steps 7 to 15). In rule 14 (planned again after it, analysed) it
  moves 18 cases "by r", whose `inner_t_r` answers the correlation, from the runs to the set
  held and keyed: `keys s` under `LIMIT 1000` and `IN` under `LIMIT 1` and `10`, and `keys u`
  (the block sorts whatever) at each `LIMIT`, `EXISTS`, `NOT EXISTS`, `IN` and `NOT IN`; timed
  here, the set is the fastest in each, the runs 5.5 to 15.5 times as slow.
  **Past part A's sizes** (the review's): at 1,000 users and 1,000,000 orders, 1,000 rows a value,
  timed here, the widening took the set for `EXISTS` and `NOT EXISTS`, 3.15 and 3.23 times the
  runs (a run priced as reading every row of its value, where it stops at the first it finds),
  so `indexed_takes(keyed)` prices an `EXISTS`'s and a `NOT EXISTS`'s run as reading the value's
  rows over those its plan's estimate finds a run (at least one): planned again, they take the
  runs there (the fastest), and at part A's four sizes and in rule 14 every plan is as before
  (`EXISTS` at 100 rows a value still the set, which won 1.7 and 2.6 times). `count` there takes
  the set, 3.51 times the runs; the rule as it was took it too, unkeyed, 4.05 times. **The
  user's word** (2 December 2026): the early stop kept, `rule_keyed` on by default (`Runner`
  stops an `EXISTS`'s and a `NOT EXISTS`'s run at its first row, and `finds` held at one keeps a
  subquery that seldom finds a row priced at `rows / v`); the `count` loss left for gate 2 and
  entered in `docs/remaining_work.md`.
- **Part B's two cases** (`tests/costs.rs`): `load_eight_b` gains `ok` and `oks` (values not side
  by side, each column indexed) and, with `stems`, `bs` and `ps{m}`; `eight_b` the groups `kept`
  (chosen, which holds `b` keyed, and `b` looked up, the keyed hold off, the order written and
  the statistics read: `lookups` as the defaults keep and batch, `lookups, kept forced`,
  `lookups, last key` and `lookups, kept off`, these three with no batch; `ok` at 1, 2, 10 and
  1,000 a value, `oks` at 1, 2 and 3; a read forced would gather no lengths and keep nothing, as
  the first try showed) and `stems` (chosen, `values
  off`, `looked up` forced, `looked up, scan held off`, `plan off`; a stem of one row, a broad one
  of 1,000 rows and none, at 100, 1,000 and 10,000 outer rows, the last two at 100 and 1,000
alone), at 100,000 and 1,000,000 rows.

**Part B started** (13:04, 2 December 2026; again at 13:13) on the laptop server, on the working tree after
gate 1 (`~/db_work/db-gate1`, copied at 12:35, `tests/costs.rs` again at 13:00 for the stems'
limit): `~/db_work/eight-b.sh`, every group at its sizes, both passes, its output in
`~/db_work/results/sql_costs_eight_b.txt`. A smoke run there at 20,000 rows, analysed, of the
`kept` and `stems` groups (`smoke-b.txt`) ran each case; a stem of one row looked up, forced,
beat the hold chosen 12 to 13 times at 100 and 1,000 outer rows, and past 10 times at 10,000.
Its `kept` group held `b` keyed in every way, so it was stopped at 13:07 (14 cases into its
first size, kept as `sql_costs_eight_b_stopped.txt`), the group's ways made lookups (above), and
it was started again; here at 20,000 rows the heuristic keeps at 2 a value (`oks`), 1.88 times
faster than the last key alone, and not at 1.

**Part B's results** (ended 18:44, 2 December 2026, 5 h 37 min; `sql_costs_eight_b.txt`, every
group at its sizes and both passes; the tree gate 1's but for `Problem::kept_cost`'s bound on
values past `KEPT_LOOKUPS` and the early stop's pricing, neither in a case of B's). A way of
the same plan as one before it was not run, and the plans were told apart by their `Debug`
forms, which do not show what a source's `As` holds (its columns named and a read of an index
alone): so B timed **no `alone off` or `named off`** where those were all that changed (three
of the five `alone` cases, every `named` one), nor `plan off` in three `alone` cases. The
harness now tells plans apart by their `EXPLAIN` lines too (`form_six`). Where a switch made no
other plan, it was not measured either: `met share off` in every `and` case, `values off` in
every stem's, `named bytes off` in every `named` one. Section 9 has no group of B's. By section:

- **7, lookups batched.** Chosen right at 100,000 rows to 3,000,000 but for two kinds of case:
  - `BATCH_ROWS`: `o_rand`, one row a lookup, at 1,000,000 rows (the one size where a batch is
    chosen): 5.0 to 5.3 times the fastest unbatched, 1.70 to 1.73 at 1,024 rows a batch, 1.00
    to 1.11 at 4,096 and 16,384; forced at 300,000 and 3,000,000 rows, 4,096 beats 1,024 by 15
    to 25%, 16,384 no better; with the outer rows in id order a batch's length changes nothing.
  - A lookup of 100 rows a value (`b_h`) batched: at random 2 to 3 times slower than unbatched
    at every size (8.4 against 4.0 times the fastest at 100,000 rows, 14.1 against 5.4 at
    300,000, past 11.5 against 7.6 at 1,000,000, past 10 against 2.8 at 3,000,000); in id order
    no faster past 100,000 rows (1.26 against 1.00 at 3,000,000). The chosen plan holds there,
    so no chosen plan batched one, but nothing in `batch_first` stops it.
  - At 3,000,000 rows `scan b; hold o AS o` is chosen over lookups: right at random (1.72 times
    faster than the best batch), 2.06 to 2.11 times slower with the outer rows in id order (1.32
    to 1.37 at 100 a lookup), the lookups' order not seen (section 4's pricing, not a batch's).
  - Gate 1's item 8: a lookup by id at random, unbatched, walks about 1,100 to 1,270 rows at
    1,000,000 rows (priced 220), about 250 in batches of 4,096.
- **6, kept** (on gate 1's tree): analysed, chosen the fastest in all 14 cases; kept beats the
  last key and none by 1.9 to 79 times from 2 a value, and where it does not keep (1 a value,
  below `KEPT_FROM`; 2 a value of `ok`, 5,000 values, past `KEPT_LOOKUPS`) the batch beats kept
  forced by 1.25 to 1.57. Not analysed, the hold is
  chosen (`scan b; hold ok AS o`) and loses 1.6 to 12.6 times at 100,000 rows and 1.6 to 143
  at 1,000,000 (`ok`, 1,000 a value), against lookups kept: the cost of gate 1's rule (known
  values only).
- **5, a stem from the outer row.** Never looked up (the stem's sixteenth): the hold chosen, and
  the lookup forced is 24 to 44 times faster for a stem of one row (past 10 at 1,000 outer rows
  and more; at 10,000 the hold was past the budget, not run), 1.29 to 1.61 times faster for a
  broad stem of 1,000 rows (scattered by id: `bs.s` is shuffled), and 1.40 to 1.56 times slower
  with no stem (2.26 to 2.82 with `hold_scan` off). Priced, a lookup by a stem past about a
  three-hundredth of its table costs a whole read (`by_id * rows` capped at the length), so the
  share is a switch: above that, never looked up; below it, always.
- **10, hops.** Right at 5 and 100,000 groups; at 1,000 never hopped, analysed or not: 1.55 to
  1.71 times slower at 100,000 rows and 15.4 to 15.8 at 1,000,000. A hop forced walks 55 to 64
  rows (`g1k` and `g100k`, both sizes; 80 to 105 at 5 groups), priced 199 at 100,000 rows and
  324 at 1,000,000 (a search, a row by id and a count): the row is never read for a key alone
  (`exec/group.rs`' `keyed_alone`), and a search in the keys' order meets its blocks cached. So
  `EXPECTED_TIMES` times 1,000 groups priced passes the scan, and on trial (385 hops at
  1,000,000 rows) the hops give up before the 1,000th group.
- **11, an `OR` and an `AND`.** An `OR` chosen within 1.03 to 1.15 of the fastest; merged where
  its arms keep 1 in 1,000 or fewer, 2.4 to 83 times faster than not. An `AND` chosen the fastest
  in every case; merged off is up to 116 times slower; `MET_SHARE` changed no plan.
- **12, past a first column.** Analysed, right (1.48 at 1,000,000 rows, 1,000 values, is the
  same read as the fastest's). Not analysed, `k = 7 AND g1k >= 0` reads `b_g1k`'s whole range,
  19.7 times slower at 100,000 rows and 155 to 183 at 1,000,000 than the skip of `b_g5`'s five
  values: the trial is offered only where the block would scan (`merged::read`'s
  `single.is_none()`), and here its single read is the range, priced above the scan.
- **13 and 14.** `plan off` 103 to 835 times slower, or stopped past 150 to 194, in the
  `named` held cases and the NULLs read alone, `alone off` 27 to 46 in order; the rest not timed
  (above). The reads alone walk
  0.24 to 0.31 rows an entry (`SLOT` 0.1; part A's slots 0.034 to 0.056); `SLOT` changed no
  choice of B's.

**After part B** (the dev PC, plans only): on the tree now, the `kept`, `batched`, `alone` and
`named` groups at 1,000,000 and 3,000,000 rows, both passes, choose the reads the server's tree
chose in 45 of 46 cases; the 46th (`ok`, 2 a value, analysed) reads the same, priced unkept
(gate 1's bound on `KEPT_LOOKUPS` in `kept_cost`, where the server's tree priced it kept). The
`kept` group gained `plan off` (`NewReads::NONE`): every one of its cases reads as
`lookups, kept off` does (`scan o; lookup b`, unbatched), so against the reads before this plan,
not analysed, section 4's keyed hold is 4.6 to 4.9 times faster at 100,000 rows with 10,000
outer rows (`ok`), 1.65 times slower with 1,000 (`oks`), and 1.13 to 1.82 times slower at
1,000,000 rows (`ok`): the lookups priced on `ROWS_A_VALUE`'s guess of 10 rows a value of
`b.x`, which has one. The batches' `plan off` (the same lookups) is 2.06 to 2.11 times faster
than the hold at 3,000,000 rows in id order (1.28 at 100 a lookup).

**Gate 2, the user's decisions** (2 December 2026): sections 7 and 9 to 14 on by default;
`SLOT` (0.1, in `read_cost`), `BATCH_LENGTH`, `BATCH_FIRST`, `BATCH_IDS`, `MET_SHARE`,
`MERGED_INDEXES`, `NAMED_BYTES`, `EXPECTED_TIMES` and `TRIAL_SHARE` as they are;
`index::read_alone_rows` as it is. Four changes:

- **Section 7**: `BATCH_ROWS` 4,096; a lookup batched only where it gives one row a value, its
  index unique with a point on every column (not a range on a unique index) or its pointed
  columns analysed at `BATCH_ONE_ROW` (2) rows a value or fewer; `Problem::kept_cost`'s
  `batched` the same rule as `join::batch_first`'s, so that a lookup past `KEPT_LOOKUPS` is
  priced unkept only where it is batched.
- **Section 10**: a hop's search in its keys' order priced `HOP_SEARCH` (35) and its probes, a
  `count` `COUNT_SHARE` of `HOP_SEARCH` and its probes (about 63 a hop and its `count(*)` with
  no probes, where the measured 55 to 64 covered both), and its row by id only where it reads
  one (not `keyed_alone`); expected: `g1k` hopped at 1,000,000 rows analysed and on trial, a
  scan at 100,000 under `EXPECTED_TIMES` 4.
- **Section 12**: the trial offered where the block's read costs no less than the scan
  (`weigh(guess, None)`), the scan the trial's budget (`TRIAL_SHARE` of its cost over a value's
  hop) and its estimate, a skip always giving up onto a scan.
- **A `LIKE` from the outer row** (section 5): `Guess::share` takes `OUTER_STEM`, a thousandth,
  for `Pattern::Operands`, a constant pattern's stem (`Pattern::Read`) a sixteenth still.

The correlated `count` (`indexed_takes` not pricing a read alone), an `OR` not numbered on a
short table, no merged read or skip under a tail with no index holding the keys, and a merged
read or skip weighed against a single read alone stay in `docs/remaining_work.md`, with part
B's findings (section 4's hold against lookups priced on a guess, a lookup kept on guessed
values, gate 1's item 8, hops and a sixteenth's stem not measured) and `BATCH_IDS`' crossing.

**Gate 2's changes** (2 December 2026). `plan/choose.rs`: `BATCH_ROWS` 4,096, `BATCH_ONE_ROW`,
`batch_worth` (the one rule), `Costed::one_row` (`Problem::one_row`: `Looked::unique`, or
`rows_a_value` of its `Pointed`), `Problem::batching` in place of `outer_rows` (each place's outer
rows and `one_row`), `kept_cost` through `batch_worth`; `HOP_SEARCH`; `OUTER_STEM` and
`Guess::share`'s `LIKE` arm split. `plan/join.rs`: `batch_first` through `batch_worth`.
`plan/group.rs`: `hops`' `keyed_alone` (as `exec/group.rs`' is: one key, the index's first
column whose entries give it, the columns named set and none but it and the ends), its hop
`HOP_SEARCH` and probes, by id only where not `keyed_alone`, a `count` `COUNT_SHARE` of
`HOP_SEARCH` and the probes. `plan/merged.rs`: the skip's trial against `scan`. `tests/costs.rs`:
`form_six` tells plans apart by their `EXPLAIN` lines too, and the `kept` group runs `plan off`.

**Gate 2's checks** (2 December 2026). The tests: four changed with the prices (the hops' trial 3
groups of `s` and of `h` in place of 2, a hop and its `count` some 63 rows walked with no row
read; `the_first_lookup_worth_batching`'s second lookup by `e`'s key, since `e_user` gives no row
a value on guessed values), and `a_lookup_batched_where_it_finds_one_row` new (a lookup through
an index not unique batched only where analysed at a row a value; by a key, on guessed values).
The plans only on the dev PC (`batched`, `hops`, `skip` and `stems`, every size, both passes),
scored against part B's timings: the `batched` group's reads as before; the stems `sel` and
`broad` looked up, the fastest way or within 1.02 of it (`sel` 38 to 44 times faster than the
hold at 100 outer rows of 100,000, past 10 where the hold was past the cap; `broad` 1.27 to
1.61), and `none` 1.40 to 1.56 times slower, as part B's switch said. Timed on the laptop server
(`sql_costs_eight_b_gate2.txt`, `skip` and `hops` at 100,000 and 1,000,000 rows, the tree with
gate 2's changes; the plans-only score cannot tell a trial from the read forced, whose reads
read the same):

- **Skips.** 1,000 and 100,000 values, not analysed: on trial over `b_g5` and kept, 20 times
  faster than the range read at 100,000 rows and 181 to 190 at 1,000,000, within 1.01 to 1.09
  of the skip forced; analysed, the skip as before. 5 values, not analysed: the trial over
  `b_g1k` gives up, 1.05 and 1.09 times the range read (the skip forced 4.7 and 7.1); analysed,
  the range read.
- **Hops.** `g5` hopped, 215 to 2,088 times faster than the scan, as before. `g1k` at 1,000,000
  rows hopped, analysed (estimated 63,000 rows walked, about 61,000 walked) and on trial, 15 to
  16 times faster than the scan; at 100,000 rows analysed a scan, and not analysed its trial
  gives up past about 198 groups, 1.12 times the scan (the hops forced 1.6 times faster than the
  scan). `g100k` on trial gives up, 1.04 and 1.08 times the scan.

The rerun of `alone` and `named` (`sql_costs_eight_b_alone_named.txt`, 100,000 and 1,000,000
rows, `form_six` telling the ways apart), which part B passed over as the same plan: section 13's
read alone 2.54 to 3.39 times faster than the rows read by id for a range of every row, 18.8 to
54.5 for a tenth, 27 to 47 in the index's order; section 14's named columns 1.20 to 1.25 times
faster with one column of eleven held, 3.1 to 8.1 for a held join of `bl`'s large rows, 7.5 to
14.4 for `bl` read by range. `named bytes off` changed no plan.

**After the review** (2 December 2026, after gate 2's checks, before step 16). A review of steps
1 to 15 reported ten findings, two of them wrong rows; each was held against the code, and those
that stood were fixed:

- **Section 9, an end with no value** (wrong rows): the row an end shows with no value was the
  first of its NULL point's even where the `WHERE`'s range bounds the column, so `SELECT min(c),
  id FROM t WHERE c > 10` over no such row showed a row whose `c` is NULL. `FromIndex::End`
  gains `nulls`, as `EdgesRead` has it (the range past the NULLs is not the `WHERE`'s), and
  `answered_rows` reads the NULL point only where it is set (`hopped`'s point always holds its
  NULLs). `an_end_with_no_value_shows_a_row_its_range_holds`.
- **Sections 9 and 10, an end not exact** (wrong rows): an end of TEXT in `nocase` took an index
  with a column after its own, which orders the ties by that column, not by id, so `min(s)` gave
  `'a'` where the map gives `'A'`, the tie of the lowest id. `answered` refuses such an index where
  the end shows its row or is not exact, `hops` where any end is not exact.
  `an_inexact_end_takes_no_index_with_a_column_after_it`.
- **Sections 4 and 5, an error of the store**: a key's value (`Loops::probe`) and a lookup's known
  value (`index::known_values`) took any error for a value that fails, trying every row; an
  `Error::Db` is raised now, only the expression's own errors try the rows. Not tested: nothing in
  the tests makes the store fail inside an evaluation.
- **`EXPLAIN`**: a held step after the first wrote no `gives up after:` line for a skip on trial
  (`Writer::step` calls `fallback` there too); and `rows: ... from the index` was written for any
  read of a source read alone, a fallback's scan among them, where only a read through the index
  of `As::alone` reads it alone, as `Fetch::alone` has it (`columns` takes the read's index,
  `index_of`). `a_joins_fallback_and_skip_explained`.
- **A join table's read weighed against a scan without its filter** (`numbers::picks`' `weigh`,
  sections 11 and 12): an index's read was priced with the filter it leaves, the scan with none;
  the scan now pays its own conjuncts for each row, as `conditions::picked`'s does. A skip on trial
  keeps the scan's read, filter aside, as what reading it costs (`Problem::step` adds the filter).
- **A kept lookup's values** (section 6): `kept_cost` priced a key by its bare outer columns
  alone, so a lookup of a bare column and an expression (`t.a = u.a AND t.b = u.b + 1`) was priced
  by the column's values; now every outer column its values read counts, each once, an
  expression's (resolved through `Known::Pending`) and a stem's among them. A departure from
  section 6's "the bare outer columns".
- **A scan held for a lookup with no stem** (section 5): kept by its values, it gathered its whole
  held table again for each key; the gathering is dropped where the table is held.
  `a_scan_held_is_not_kept_again`.
- **A batch's row past its budget** (section 7) read its index again for the ids it had gathered;
  `Outcome::Ids` holds them alone, read sorted.
- **A skip's hop** (section 12) was priced a row by id where the index's entries give the first
  column's value, which `exec::skipped_ids` takes (step 13); `skips_weighed`'s hop is two
  searches.
- **Section 10's hop that reads no row** (`keyed_alone`, step 13 and gate 2) was decided twice:
  the plan from the columns its outputs, sort keys and `HAVING` name, the executor again from
  `As::columns`, which a `count` of a NOT NULL column holds and a block naming every column
  leaves unset. So `SELECT a, count(b) FROM z GROUP BY a` was priced reading no row and read one
  a group, and `kv (k, v NOT NULL)`'s `count(v)` read one a group. `Hops::keyed_alone` is decided
  once, in `hops`, under `NewReads::alone` (section 14's switch, in place of `named`, which it
  needed only for `As::columns`), and `hopped` reads it. `a_hop_reads_no_row_as_priced`.

Not fixed, entered in `docs/remaining_work.md`: a lookup past `KEPT_LOOKUPS` values that
`batch_first` does not batch is neither kept nor batched (whether it is batched is known only once
the loops are chosen); `decode_body_of`'s allocations; and, found while fixing the last, a hop that
reads its row for its key alone where the group shows an end's row. A quantified comparison's
edges read whole rows, as step 13's notes chose.

The tests: seven new in `new_reads` (each named above, and
`an_or_at_a_joins_table_weighed_with_its_filter` and `a_kept_lookup_of_an_expression_costs`),
each failing with its fix taken out but the
`EXPLAIN` one's skip budget, which rounds to one either way; `skips_weighed`'s hop priced as
it reads. No other test, script or pinned plan moved. `cargo test` (the whole workspace): the
library 1,479 passed, 8 ignored; the binaries, `sqlparse` and the doc tests passed; clippy and
`cargo fmt --check` clean. Earlier full runs, while another `cargo run --release` job ran on the
PC, failed two timing tests outside the SQL layer each time (`transport::local`'s batches, and
`transport::sim`'s stopped thread or `service::sync`'s rename), each passing alone; the cause is
not established.
The weighing fixed (the join's scan, a kept lookup's values, a skip's hop and a hop's row)
changes what the planner picks after gate 2's measurements, and is not measured on the laptop
server.

**The review's second look** (2 December 2026) found two more in section 14, both fixed:

- **A `SELECT DISTINCT` read alone** kept its rows by id in its estimate: `block::one` took the
  saving (`alone_saved`) only from a grouping's read (`is_some_and` of the grouping), never a
  plain `DISTINCT`'s, though `numbers::pick` priced it alone and `EXPLAIN` wrote `rows: ... from
  the index`. `a_distinct_read_alone_costs`.
- **The order with no `LIMIT` read alone** (`order::alone_in_order`) asked the index to give the
  sort keys' columns too, which it drops and nothing then reads; so `SELECT 1 FROM z ORDER BY a`
  (`a` INTEGER that may be NULL) and `SELECT a FROM z WHERE a = 1 AND b > 0 ORDER BY b` scanned
  or read rows and sorted. It is given the outputs' columns alone (`block::outside_of`); the
  pick keeps the outputs and the keys. `an_index_alone_in_the_order_of_keys_not_named`. The pick
  still weighs no index for an order with no `LIMIT`, so `WHERE a = 1 ORDER BY b` reads `z_a`,
  which holds no `b`, and sorts.

Each new test fails with its fix taken out. `cargo test` (the whole workspace): the library
1,480 passed, 1 failed (`transport::sim`'s stopped thread, a timing test, which passed alone),
8 ignored; the binaries, `sqlparse` and the doc tests passed; clippy and `cargo fmt --check`
clean.

**Step 16: the guide, the rules files and the tidy-up** (2 December 2026), section 20.
`docs/client/sql.md`: the opening and section 1 (several indexes, a read past a first column,
the columns named and an index alone; a held table keyed); section 3's `create_plan` (the
lengths a block reads where several indexes, a skip or hops could be weighed, and an `OR`'s
parts counted); in section 4, "Aggregate queries" (`count`, `min` and `max` from an index, the
row a `max` shows, a grouping by hops and their numbers), "Joins" (a held table keyed, a value
known from the outer row and what one that fails does, a lookup's scan held, lookups kept and
batched, a held row's bytes by its columns named, the `Debug` form), "Subqueries" (a
quantified comparison's edges, the rule widened with the set keyed, `takes_with`'s `finds`
for an `EXISTS` alone, a set keyed), "Reading through an index" (several indexes, past a first
column, the columns named, an index read alone and the order with no `LIMIT`, the `Debug`
form, a join's values, the known limit reaching an `OR`), the writes' reads, and `EXPLAIN`'s
and `EXPLAIN ESTIMATE`'s tables, what is decided when a statement runs, and the estimate's
prices (`SLOT`, `KEY`, `KEPT`, `HOP_SEARCH`); section 5.6 (a key's pairs, a known value that
fails, a batch's errors, an answer from an index), section 9 and section 10 (rule 16 changed,
rules 33 and 34 new). `introduction.md` section 4's summary of `sql` and `tables.md` section
10's line on it (no call of `sql` changed). `docs/client/tables.md` checked against
`Table::choose`, `entry_value`, `get_of`, `rows_of`, `index_entries` and `index_entries_rev`:
as they read. `.claude/rules/sql.md` (the status, the `Choices` paragraph,
`explain.rs`, `plan/block.rs`, `numbers.rs`, `sub.rs`, `conditions.rs`, `group.rs`, `index.rs`,
`join.rs`, `choose.rs`, the new `plan/merged.rs`, `order.rs`, `exec.rs` and its `note`
counters, `exec/join.rs`, `exec/group.rs`, `exec/subquery.rs`, the tests, part eight of `costs`
and its variables, the stack's shapes, "Adding a form of expression"),
`.claude/rules/client-guide.md` (the `sql` and `tables` rows), `.claude/rules/sqltest.md`
(`index/reads.sqltest` and step 15's cases, 606 tests), `AGENTS.md` ("Plans not built yet": one
plan), and `docs/remaining_work.md` (its first line's date, section 1, section 3, section 8's
stage 8 and each point it names marked built, and "What stage 8 leaves" checked against
section 22, the gates and the review, section 22's items and three of the review's added).
`docs/sql-rule14-items-plan.md` was current already.

Found on the way: **five `EXPLAIN` asserts of two of the guide's snippets had been stale since
steps 12 and 13** (the `columns:` and `rows: ... from the index` lines), and are fixed; every
snippet of `sql.md` (19, one new, of the new reads' lines) was run as one throwaway example
and passes, the example and its data deleted after. The `EXPLAIN ESTIMATE` example's numbers
are its test's lengths priced as before the heuristics plan (a test's lengths take
`Tuning::NONE` and `NewReads::NONE`); the guide now shows them priced by default (716, 858 and
1,574), pinned by `estimates.rs`' `the_guides_example_priced_by_default` (added after a review
of step 16, as were two more stale items of the guide's section 9: a join's `ORDER BY` read in
an index's order, now "with no `LIMIT`", and a read in an index's order weighed for a join's
first table, both stage 7's; and a skip's hop priced a row by id where the entries do not
give the first column's value). The guide's section 9 still
listed stage 7's grouping read in its keys' order and its groups read backwards as not done;
both taken out.

The checks: `cargo test` (the whole workspace): the library 1,482 passed (1,481 before the
pinned example), 8 ignored; the
binaries, `sqlparse` and the doc tests passed; `cargo clippy --all-targets -- -D warnings` and
`cargo fmt --check` clean; every changed file CRLF.
