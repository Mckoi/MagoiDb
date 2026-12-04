# Stopping a running statement: implementation plan

A statement that has started runs to its end today, however long that takes and whoever is still
waiting for it. This plan lets another thread stop one: because its client cancelled it or went
away, because it ran too long, or because it holds too much memory. A write can be stopped too, and
then its transaction is over.

```text
  another thread                  the statement's thread
  --------------                  ----------------------
  flag.stop(TimedOut)  ------->   the next check finds the flag set
                                    |
                                    +-- nothing written yet:  Error::Stopped, the transaction
                                    |                         is as it was and can go on
                                    |
                                    +-- part way through      Error::Stopped, the transaction
                                        its writes:           is over: every later call on it,
                                                              and its commit, is refused
```

**Status:** written on 4 December 2026 against `48d52d1`. Not built. You settled one point before
it was written: writes can be stopped, and a stopped write ends its transaction **(decided)**. You
confirmed all nine [assumptions](#assumptions) as written the same day, so none is open. Most of the
design was built in a scratch copy and measured (section 12). The calls that let any data model use
the flag (section 5) were added later, at your request.

In short:

1. **A flag, given to one statement** (section 3). `sql::execute_with` takes it. Setting it from any
   thread stops that statement and no other. Any other data model can use it too (section 5).
2. **Checked in two places** (section 4): the executor's row loop, and the tree's reads and edits.
   Between them they cover scans, joins, groupings, planning, `ANALYZE`, index builds and writes.
3. **A stopped statement changed nothing, or its transaction is over** (section 5). There is no third
   case. The prototype was stopped at each of the 10,254 checks that 13 statements make.
4. **Limits on memory and on a result's size** (section 6) set the same flag.

Eight things are easy to miss:

- **A thread cannot be killed safely**, so the statement has to stop itself. Anything that runs long
  without a check cannot be stopped. Section 7 lists what is left.
- **Checking the row loop alone is not enough.** An `UPDATE` of a million rows took 44 s, where a
  scan of them took 0.6 s: nearly all of it must have been inside `tables`.
- **`LIKE` can run for hours on one row**, since its cost grows with the value's length times the
  pattern's. Two constants are compared while the statement is planned, before any row.
- **Two places treat an error as "this value fails, try every row"** (`exec/join.rs`' `probe`,
  `plan/index.rs`' `known_values`). A stop must not be lost there. The tree's error passes through
  both, and the flag stays set, so the next check would find it in any case.
- **A check must come just before a write's first edit.** Without it, a stop that arrived during a
  long sort ends the transaction though nothing was written (seen, on an index build).
- **An `INSERT` takes its row ids before its first edit**, so a stop between the two must give them
  back: a refused batch takes none.
- **`ANALYZE` with no table writes each table's statistics as it goes**, so a stop could leave some
  of them written. It has to read every table first (seen, and fixed in the prototype).
- **A failed write leaves its transaction readable today.** One test pins that
  (`a_call_that_fails_part_way_leaves_a_transaction_that_cannot_commit`), and it changes.

## 1. Terms

- **The flag**: a `StopFlag`, shared by the statement's thread and whoever may stop it.
- **A check**: a place in the code that looks at the flag.
- **An ended transaction**: one whose write failed part way, stopped or not.

## 2. What a caller sees

```rust
let stop = StopFlag::new();
let limits = Limits { stop: stop.clone(), memory: 256 << 20, result: 64 << 20 };
// Any thread, at any time: stop.stop(StopReason::Cancelled);
match sql::execute_with(&mut tx, &prepared, &params, &limits) {
    Err(sql::Error::Stopped(why)) if tx.is_ended() => { /* begin again */ }
    Err(sql::Error::Stopped(why)) => { /* tx can go on */ }
    other => { ... }
}
```

| New | Where |
| --- | --- |
| `StopFlag` (`new`, `stop`, `reason`), `StopReason` (`Cancelled`, `TimedOut`, `Closing`, `Memory`, `ResultTooLong`) | `magoi`, defined in `btree` |
| `Tx::set_stop`, `Tx::check_stop`, `Tx::stop_flag`; `View::set_stop`, `View::check_stop` | `magoi` |
| `Tx::stoppable(&flag, f)`, `Tx::stop_flag`, `Tx::is_ended`, `Tx::analyze_all` | `tables` |
| `execute_with`, `Limits`, `Error::Stopped(StopReason)` | `sql` |

- `execute` takes no flag and no limits. Two things change for it too: an ended transaction refuses
  everything (section 5), and a long `LIKE` between constants is no longer evaluated while the
  statement is planned (section 4).
- **The first reason given is kept.**
- **A flag set before the statement starts** stops it at its first check. One set after it has ended
  does nothing, since the next statement has a flag of its own.
- **If the flag is set, any error is `Stopped`.** A statement that finished first gives its result.
- **No clock is read in `db`.** Whoever wants a time limit sets `TimedOut` when the time is up.

## 3. The flag

`StopFlag` is an `Arc<AtomicU8>`: 0, or the reason. `magoi::Tx::set_stop` puts it in the transaction's
tree (`btree::Access`). `tables::Tx::stoppable` does that, runs the closure it is given, and takes the
flag out again, and `execute_with` is `stoppable` around planning and running. `magoi::Tx::commit`
takes out any flag still there before it starts, so no commit can be stopped.

A lease of row ids, which an `INSERT` may commit on its way, has a tree of its own and is not stopped.

## 4. Where it is checked

| Check | What it covers |
| --- | --- |
| `Access::read_branch`, `Access::read_leaf` | every block read: scans, planning, `ANALYZE`, index builds, a write's own checks |
| `Cursor::new`, `Cursor::begin` | the same over rows the transaction has not committed, which read no block |
| `BTree::splice` | every edit |
| `BTree::bounds`, `BTree::read_in`, `BTree::next_key_in` | a record's length, a record read whole and a list of keys, where nothing is read from a block: `tables` hardly uses them, and other models may |
| `exec::keeps` | every row a filter or a join tries, held rows included |
| `exec::outputs` | every result row, which can be made after the last read |
| `Held::window_rows` | the end of a sort, every 1,024 rows |
| `like::matches` | one long `LIKE`, every 65,536 steps |

- **The tree raises `BTreeError::Stopped`**, which every caller already handles as it does a block
  that cannot be read. `execute_with` turns it into `Error::Stopped`.
- **The executor asks through `Env::subqueries`** (`Subqueries::stopped`), so `Env` does not grow.
  `Runner` keeps a reference to the flag: asking the transaction each time made a scan 3% slower.
- **The end of a sort** pops its heap row by row, in place of `into_sorted_vec`. A run sorted inside
  an ordered read keeps `into_window`, since it is never longer than the `LIMIT`.
- **While a statement is planned** there is no executor to ask, and `stopped` answers yes. A long
  `LIKE` between constants then gives up, is not folded, and runs at the first row, under the flag. In
  a `LIMIT` or a `DEFAULT`, which are settled while planning, it is an `Evaluation` error.

## 5. After a stop

**A stopped statement changed nothing, or its transaction is over (decided).**

- **`tables::Tx` already marks itself** (`interrupted`) when a call fails inside its edits (`steps`),
  and refuses to commit. `steps` now checks the flag before its first edit, so a stop up to that point
  changes nothing. `insert_batch` gives its row ids back where `steps` stopped so.
- **An ended transaction refuses everything**: reads, writes, changes of schema and the commit, each
  with `tables::Error::Interrupted`. The test is one line (`alive`) in `open`, which every call with a
  `Table` goes through, and in the eight that take none: `create_table`, `load_table`, `drop_table`,
  `table`, `tables`, `index_table`, `index_names` and `Snapshot::record`. `Snapshot::keys` gives the
  error as its one item.
- **This holds for any write that fails part way**, not only a stopped one (assumption 1).
- **`ANALYZE` reads every table before it writes any** (`Tx::analyze_all`), so it follows the rule.
- **Nothing has to be undone.** A transaction's edits are its own until it commits, and dropping it
  discards them.

### Other data models

The flag is below `tables` and SQL, so any data model can use it, also one written outside this crate:
its transaction holds a `magoi::Tx`.

```rust
self.tx.set_stop(Some(stop.clone()));
let result = self.search(query);    // every tree read and edit in it looks at the flag
self.tx.set_stop(None);             // a stop is magoi::Error::Tree(BTreeError::Stopped)
```

The tree's checks come with it. The rest is the model's:

- **It calls `check_stop` before the first edit of a write**, so that a stop up to then changes nothing.
- **It ends its transaction when a write of several edits stops part way**, as `tables` does.
  `magoi::Tx` refuses to commit after an edit that failed, but not after a read that failed between two
  edits.
- **It calls `check_stop` in long work that reads nothing**, such as a sort.
- **It counts its own memory.** Section 6's limits are the SQL layer's.

`named` does not change: its calls are short, and its transaction already refuses to commit after a name
call that failed part way.

## 6. Limits on memory and results

Only a join's held tables have a limit today, 64 MiB. A sort, a grouping or a result can take all the
memory there is.

- **`Runner` counts the bytes of rows held**, as `join::held_bytes` counts a held table's. Past
  `Limits::memory` it sets the flag with `Memory`, and the next check stops the statement. So no
  holder of rows needs a new error path.
- **A `Charge`** belongs to each holder, adds what it takes, and gives it all back when it is dropped.
  A subquery that sorts for each outer row is therefore not counted again and again.
- **Counted**: a sort, less the rows a `LIMIT` drops; groups, and what their `DISTINCT` aggregates
  keep; `SELECT DISTINCT`; a `UNION`'s rows seen; a subquery in `FROM`; an `IN`'s set; the rows of a
  result; the rows a write gathers.
- **`Limits::result`** is the most bytes a query's result may take, and sets
  `ResultTooLong`.
- **Not counted**: a join's held tables and the tree's edits, which have limits of their own; row ids
  gathered from an index, 8 bytes each; and the copies `tables` makes of a write's rows, of an
  index's keys and of the columns `ANALYZE` reads (section 11).

## 7. What still cannot be stopped

| What | How long |
| --- | --- |
| A commit | 0.6 s for a million rows. Stopped part way, it might or might not have been committed. |
| The sort inside an index build | 1 s or more for a million rows of text |
| A read whose block servers do not answer | 30 s with three copies: two rounds of three tries, 5 s each |
| A lease of row ids | one small commit |
| Choosing a join's order | 89 ms for 40 tables |
| Freeing what the statement held | 20 to 90 ms for a million rows |
| Other work on rows already in memory: sorting a held table's key or an `IN`'s set, handing groups to a sort | not timed |

## 8. Tests

On the simulated cluster, unless said otherwise.

- **Stopped at every check** (`StopFlag::after(n)`, for the tests, sets itself at its `n`th check).
  For a query and for each kind of write and schema statement, with `n` from 1 until the statement
  finishes, one of two things holds:
  - the tables, the system tables and the base are unchanged, the commit sends nothing, and the same
    statement then runs in the transaction, its row ids the ones it would have had;
  - or the transaction is ended, and every call on it is refused.
- **Each row of section 4's table**, so that a missing check fails a test of its own: a cross join of
  held rows; a scan, an index build and an `ANALYZE` of rows not committed; the end of a sort; a
  `LIKE` on a row, between constants, and in a `DEFAULT`.
- **The flag**: set before the statement; after it; twice, for two reasons; with another error; and a
  second statement with a new flag in the same transaction.
- **An ended transaction**: each public call of `tables::Tx`, after a stop and after a damaged record.
- **Each holder of section 6**, just under the limit and just over; a sort for each outer row, under a
  limit that one sort fits in and all of them together do not.
- **Any model**, on a bare `magoi::Tx` and a `magoi::View`: a scan, a list of keys and an edit stopped,
  over committed records and over the transaction's own; and a commit with a flag left set, which
  goes through.
- **`depth`** on 448 KiB, and **two threads** on a `Magoi::local` system, one stopping the other.

**Deliberate breaks**, each seen to fail a named test: the check before the first edit left out;
the check in `Cursor::begin` left out; the flag left in the transaction after the statement;
`commit` leaving a flag in; `alive` left out of `table`; `ANALYZE` writing table by table; a
`Charge` that gives nothing back; `stopped` answering no while planning.

## 9. Build order

Each step ends with `cargo test`, `cargo clippy --all-targets -- -D warnings`, `cargo fmt --check`
and a report. No step makes a commit.

1. **Below SQL**: the flag, the tree's checks, `magoi`'s calls and `tables::Tx` (sections 3 and 5), with
   their tests.
2. **The SQL layer**: `execute_with`, the executor's checks and `LIKE` (section 4), and the test that
   stops at every check.
   - `src/bin/sql.rs` and `src/sqltest/report.rs` match every `sql::Error`, and take the new one.
     No script gives a flag, so `docs/sqltest.md` does not change.
   - `tests/costs.rs` caps a slow statement with a hook that panics (`note::stop_at`). It takes the
     flag, and the hook goes.
   - *Gate, yours, only if it fails:* on the laptop server, a scan, a held join, a sort and a grouping
     each at most 2% slower. Otherwise the row loop looks at the flag every 64 rows.
3. **The limits** (section 6).
4. **Documentation and tidy-up** (section 10).

`docs/sql-server-plan.md` needs all four before its step 4. Its section 10, item 1 is now this plan.

## 10. Documentation

- `docs/client/sql.md`: `execute_with`, `Limits`, `Error::Stopped`, what can be stopped, and an ended
  transaction. `docs/client/tables.md`: the four new calls, and `Interrupted`, now given by every
  call. `docs/client/introduction.md`, section 4: the new calls. `docs/client/merge-functions.md`, section
  4: what section 5 here says of other data models, its snippet compiled from outside the crate.
- `.claude/rules/`: `btree.md`, `magoi.md`, `model.md`, `tables.md` and `sql.md`, the last two also
  for what a new statement or a new holder of rows must do (one call on `tables`; a `Charge`).
- `AGENTS.md` and `docs/remaining_work.md`.

## 11. Later

Entered in `docs/remaining_work.md`, section 5, "Stopping a statement".

- **Stopping a wait for a block server**, by waiting in short slices.
- **A limit on the memory `tables` takes**: a write's copies, an index build and `ANALYZE`.
- **A stop in an index build's sort.**
- **Savepoints**, so that a stopped write need not end its transaction.
- **A time limit and Ctrl+C in the `sql` shell.**

## 12. What I checked

**Built in a scratch copy**, since deleted: sections 3 to 5, and section 6 for sorts, groups, results
and subqueries in `FROM`. It came to about 340 lines over 17 files. All times are from the
development PC, in a release build, in the single shape.

- **The library's tests**: 1,521 passed, 8 were ignored as always, and one failed, the test named at
  the top of this plan.
- **The stack**: `depth` passed three runs on 448 KiB, leaving out the one shape that overflows there
  without the change too.
- Both ran before the last two changes: `Runner` keeping the flag, and `analyze_all`.
- **Stopped at every check**: a query, two `UPDATE`s, an `INSERT ... SELECT`, a `DELETE`, six schema
  statements and `ANALYZE` of one table and of all. All 10,254 stops kept the rule of section 5, once
  `ANALYZE` was fixed.

| Stopped while running | Ended after | Transaction |
| --- | --- | --- |
| A cross join of a million rows with themselves | 19 ms | goes on |
| A grouping of a million rows | 47 ms | goes on |
| A sort of a million rows, all of them read | 91 ms | goes on |
| `ANALYZE` of a million rows | 25 ms | goes on |
| An index build on text, a million rows, in its sort | 1.0 s | goes on |
| One `LIKE` of 400,000 characters (66 s unstopped) | under 1 ms | goes on |
| An `UPDATE` of 131,072 rows, at 20% of its time | 5 ms | goes on |
| The same at 50%, 70% and 90% | 20 ms | over |
| A `DELETE` of 131,072 rows at 50%, 70% and 90% | 6 to 10 ms | over |

| The cost, with no flag given (mean of six, each the best of five) | Before | After |
| --- | --- | --- |
| A scan of a million rows | 494 ms | 498 ms |
| A join of 3,000 held rows with 3,000 | 521 ms | 529 ms |
| A sort of a million rows | 2,549 ms | 2,561 ms |
| A grouping of a million rows | 2,064 ms | 2,094 ms |

**SQLite 3.50.4**, run for assumptions 1 and 8. A write interrupted inside a transaction rolls the whole
transaction back, and an interrupted query leaves it open. A write that finds the disk full is undone
alone, and the transaction goes on. A `LIKE` pattern over 50,000 bytes is refused, and one of 49,999
against 99,998 characters took 4.8 s.

**Not checked:** the cost with a flag given, or on the laptop server (step 2); the holders of section 6
that the prototype did not count; `Limits::result`, which it did not have; a `Charge` giving back what
a finished sort held; row ids given back; how much memory a write's copies take; `Snapshot::keys` on an
ended transaction; the flag on a model other than `tables`, with the three `BTree` checks it adds.

## Assumptions

**Decided by you, 4 December 2026:** writes can be stopped, and a stopped write ends its transaction.

**Confirmed by you as written**, 4 December 2026, each with its other choice:

1. **Any write that fails part way ends its transaction**, a block that could not be read among the
   causes. *Other choice:* only a stopped one, and reads go on after the others as they do today.
2. **The flag is passed to the transaction.** *Other choice:* kept for the thread, with fewer changes,
   but it would also stop the lease an `INSERT` commits on the same thread.
3. **The caller keeps the time.** *Other choice:* a time limit in `Limits`, the clock read every so
   many checks.
4. **An error met while the flag is set is reported as `Stopped`.** *Other choice:* the error itself,
   if it came first.
5. **Memory is counted by the rows held.** *Other choice:* every allocation of the thread, which needs
   no counting in the executor. But a block read is allocated by a server's thread and freed by the
   client's, so a long scan would hide what the statement holds.
6. **`execute` has no limits**, as today. *Other choice:* a default memory limit for every statement.
7. **A commit is not stopped.** *Other choice:* stopped until it is sent, while it writes its blocks.
8. **A long `LIKE` in a `LIMIT` or a `DEFAULT` is refused**, past 65,536 steps, and one between other
   constants waits for the first row. This holds under plain `execute` too. *Other choice:* the flag
   passed to the planner's own evaluation, so that nothing changes without one.
9. **The tests are in Rust**, since a script file cannot set a flag. *Other choice:* a directive for
   the script files, such as a memory limit.

## Implementation notes

None yet.
