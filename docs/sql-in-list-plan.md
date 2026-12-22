# A constant `IN` list, searched sorted: implementation plan

`x IN (1, 2, ..., 100)` compares `x` with each element in turn, for every row, until one is equal. This plan sorts a
list of constants once, when the first row reaches it, and searches it from then on.

```text
  WHERE x IN (100 constants), a row that is not in the list

  today:            100 elements evaluated and compared     574 ns
  with this plan:   7 comparisons                            40 ns
```

**Status:** written on 22 December 2026 against `cf1d74d`, and built the same day, its three steps. You confirmed all
eight [assumptions](#assumptions) as written, and kept it as built at step 3's gate
([Implementation notes](#implementation-notes)). It takes up the entry "An `IN` of a list searched element by element" of
`docs/remaining_work.md`, section 8, which you left as work of its own at the filter-order plan's gate 2.

In short:

1. **The search exists already.** An uncorrelated `x IN (SELECT ...)` keeps its values as a `Set`, sorted, and
   searches it (`eval.rs`). A list of constants is made into the same thing.
2. **No answer changes, no error, no plan and no `EXPLAIN` line.** The list stays as written; the sorted copy stands
   beside it.
3. **It is sorted when the first row needs it**, not when the plan is made, the one departure from the entry. Section 3
   says why.
4. **Lists of fewer than 4 elements stay as they are**: there a search gains little or loses.

I built a prototype in a copy of the tree to measure it (section 5). On whole queries over 200,000 rows, 100 integers
took 0.63 of the time, 100 texts 0.47 and 1,000 integers 0.15.

Five things are easy to miss:

- **Elements of one list can compare in different ways.** In `i IN (1, 2.5)` the 1 is compared as an INTEGER and the
  2.5 as a number, and in `s IN ('a' COLLATE nocase, 'b' COLLATE binary)` each has its own collation. One order does
  not serve them all, so there is a set for each way of comparing (section 2).
- **Sorting early can panic.** `(SELECT NULL FROM t LIMIT 1) IN (1, TRUE)` binds, since an operand of no type compares
  with anything, and its elements have two types. `Set::of` expects one. It is never reached by a value that is not
  NULL, so a list sorted only then is safe (section 3).
- **The random tests write lists of three elements at most**, which the search would never see. They need a way to
  search every list, whatever its length (section 4).
- **A long `IN` is in the filter even on an indexed column.** Past 64 points an index is not used, so `id IN (100
  constants)` on a key walks the whole table and tests every row. This plan makes the test cheap, not the walk.
- **The planner changes lists after they are bound.** It makes an `IN` of an `OR`, moves copies through equalities, and
  puts constants where columns stood. Whatever is sorted must never outlive such a change (section 2).

## 1. What is searched

| Form | Searched |
| --- | --- |
| `x [NOT] IN (constants)`, 4 or more | Yes. A parameter is a constant, and so is a part folded to one |
| `c = 1 OR c = 2 OR ...` in a filter, which the planner makes an `IN` | Yes, the same |
| Fewer than 4 elements | No |
| A list with any element that is not a constant (`x IN (1, 2, y)`, or one that fails, `1 / 0`) | No: in turn, as today |
| `(a, b) IN ((1, 2), ...)`, rows | No (section 7) |
| `x IN (SELECT ...)` | Already |

It holds wherever the expression stands: a `WHERE`, an `ON`, a `HAVING`, a select item, an assignment.

## 2. The list and its sets

`Bound::In` holds `list: Vec<(Bound, By)>` today. It becomes `list: Box<List>`:

```rust
/// An `IN`'s list, and what it is searched by.
pub(super) struct List {
    elements: Vec<(Bound, By)>,
    /// Made when a value first reaches the list: `None` within for a list taken in turn.
    searched: OnceLock<Option<Box<Searched>>>,
}

/// The constants of a list, by how each compares with the operand.
pub(in crate::sql) struct Searched {
    sets: Vec<(By, Set)>,
}
```

- **A set for each `By`.** Almost every list has one. A list of INTEGERs and REALs has two, as may one with a NULL
  written in it. TEXT has one for each collation.
- **Making it** (`Searched::of`, not inlined): `None` for an element that is not a `Bound::Const`, or for two types
  under one `By`; else the values gathered by `By` and each group given to `Set::of`.
- **Changing the list drops the sets.** `List` gives its elements to read freely; the one way to change them
  (`iter_mut`, which `Bound::parts_mut` uses) empties `searched` first. A clone starts without its sets.
- **Two lists are equal if their elements are**, and `Debug` writes the elements alone, so that `Bound::same`, the
  pinned plans and `EXPLAIN` see what they see now.
- **`Bound` stays at 64 bytes** (measured in the prototype). The box is what keeps it so: the frames that recurse over
  an expression hold a `Bound`'s fields, and the deepest test runs within a few hundred bytes of its stack.

The places that read a list (`explain.rs`, `index.rs`, `conditions.rs`, `choose.rs`, `proofs.rs`, `from.rs`) are
unchanged but for how they borrow it, a handful of lines in the prototype. The two that build one
(`Binder::in_list`, `conditions::one_column`) call `List::of`.

## 3. Evaluating it

In `eval::in_list`, after what is there today for an empty list and a NULL operand:

```text
  the list is empty            -> FALSE                                    (as today)
  x is NULL                    -> NULL                                     (as today)
  SEARCHED_FROM or more, and constants alone:
      x is in one of the sets  -> TRUE
      else a NULL was written  -> NULL
      else                     -> FALSE
  otherwise                    -> each element in turn                     (as today)
  NOT IN                       -> the negation, NULL staying NULL          (as today)
```

- **The answers are the same.** A set compares by `eval::order` with the list's own `By`, the function used today.
  `Set` already relies on that order being one order for INTEGERs and REALs together: an INTEGER stands exactly where
  its value would among the REALs.
- **No error can move.** Constants raise nothing when evaluated, and `Bound::fails` calls such an `IN` safe today.
- **The search is in a function of its own**, not inlined, since `in_list`'s frame is on the stack once a level of a
  chain of `IN`s.

**Why at the first row, not when the plan is made**, as the entry has it:

- It is the only moment the list is known to be final, with no pass over a finished plan to add and keep complete.
- A list that an index answers, or that no row reaches, is never sorted.
- It makes the list of two types above safe with no rule of its own, because `x` is known not to be NULL.

SQLite does the same: it builds a table of the constants once, at the first row that needs it (`Once` in its
program, 3.50.4). An uncorrelated subquery's set is made that way here too.

**What it costs.** The sort takes as long as some 7 to 19 rows that find nothing in the list today, so a filter over a
handful of rows loses a few microseconds at 100 elements (4 for integers, 20 for `nocase` texts), against some 280 to
parse and plan the statement. The sets hold a second copy of the constants for as long as the plan lives. Neither
that nor the plan's own copy is counted in the statement's memory limit.

## 4. Tests

- **`List`** (unit tests): the sets for one type, INTEGERs with REALs either way round, two collations, a NULL alone and
  among others, duplicates; no sets for an element that is a column, a captured value, or `1 / 0`; a change of the
  elements drops the sets; a clone and `==`.
- **The edges**: `0.0` and `-0.0`, a NaN of each sign, INTEGERs past 2^53 beside the REALs nearest them, the least and
  greatest INTEGER, empty texts and blobs, texts equal under `nocase` alone.
- **The untyped operand**: `(SELECT NULL FROM t LIMIT 1) IN (1, TRUE, 2, FALSE)` gives NULL.
- **Search against turn**: `SEARCHED_FROM` gets a number a test sets for its thread, as `BATCH_ROWS` has. Random lists
  of 0 to 40 constants of each type, with NULLs and mixed collations, give the same value both ways for every row.
- **The oracles**: `model`, `oracle` and `write_model` run half their statements searching from 1 element, and
  `model`'s generator now and then writes a list of up to 12, most of them constants.
- **After a rewrite**: an `OR` made an `IN`; one copied through an equality of a join; a constant put in a list by a
  merged subquery in `FROM`; a parameter's values, changed between two runs of one prepared statement; an `IN` inside a
  correlated subquery.
- **Scripts**: cases in `sqltests/logic/between-in`, `compare/numbers` and `compare/collations` with lists of 4 or more.
- **`depth`** on 448 KiB, with a shape added: `IN`s nested in their operands, each with a list of 4 constants.

**Deliberate breaks**, each seen to fail a named test: one set for every `By`; a NULL in the list forgotten; the sets
kept across a change of the elements; the search run before the look at a NULL `x`; `NOT IN` not negated.

## 5. What I measured

On the development PC, a release build of the prototype. These choose the shape; step 3 measures again on the laptop
server.

**One evaluation**, ns, in turn (a value found, on average; a value not found) and searched (the same two):

| Elements | INTEGER, in turn | searched | TEXT `binary`, in turn | searched | TEXT `nocase`, in turn | searched |
| ---: | --- | --- | --- | --- | --- | --- |
| 1 | 10, 12 | 13, 13 | 17, 18 | 18, 19 | 24, 25 | 27, 27 |
| 2 | 13, 17 | 15, 15 | 25, 33 | 23, 25 | 34, 44 | 36, 36 |
| 3 | 16, 23 | 15, 17 | 31, 43 | 26, 31 | 44, 64 | 38, 45 |
| 4 | 19, 29 | 17, 19 | 39, 58 | 31, 33 | 63, 92 | 44, 49 |
| 16 | 56, 102 | 23, 26 | 125, 205 | 47, 58 | 194, 348 | 84, 90 |
| 100 | 295, 574 | 36, 40 | 673, 1,261 | 88, 100 | 1,081, 2,122 | 147, 168 |
| 1,000 | 2,780, 5,618 | 77, 87 | 5,939, 11,825 | 138, 152 | 10,249, 20,547 | 220, 247 |

INTEGERs against a list of REALs are as INTEGERs. The search loses at 1, by 1 to 3 ns, breaks even at 2, and wins from
3 in each type, for a value found and for one not. `SEARCHED_FROM` starts at 4, where the gain is clear of the noise.

**One case loses at any length**: a value that is always the first written. In turn it costs about 10 ns (one element's
time); searched among 100 integers, about 36. A row walked costs about 1,000.

**Whole queries** over 200,000 rows read whole, the least of five runs, from the plan to the last row:

| Filter | In turn | Searched | |
| --- | ---: | ---: | ---: |
| No `IN`: `x < 0` | 196 ms | 193 ms | 0.99 |
| `x IN` 2 integers, none found | 197 | 197 | 1.00 |
| 4 | 200 | 199 | 1.00 |
| 10 | 209 | 201 | 0.96 |
| 100 | 319 | 200 | 0.63 |
| 1,000 | 1,404 | 207 | 0.15 |
| `kind IN` 100 integers, every row found | 266 | 211 | 0.79 |
| `id IN` 100 integers, `id` the key | 319 | 201 | 0.63 |
| `body IN` 100 texts, none found | 486 | 230 | 0.47 |

**The prototype's tests.** With every list searched, whatever its length: the 719 tests of `magoidb::sql` but `depth`, and
the 68 of the script files, all passed, unchanged. `depth` passed once on 512 KiB and once on 448 (without the one shape
known to overflow there), which is not yet the 10 runs the step asks. The panic of section 3 is real: the sets of
`(1, TRUE)` made early panic in `Set::of`, and the statement above gives NULL when they are made at the first value.

## 6. Build order

Each step ends with `cargo test`, `cargo clippy --all-targets -- -D warnings`, `cargo fmt --check`, the files converted
back to CRLF, and a report. No step makes a commit.

1. **The list and its search** (sections 2 and 3): `List`, `Searched`, `in_list`, the number a test sets; the unit
   tests, the edges, the rewrites, the scripts; `depth`. `server/` built once, since it consumes the crate.
2. **The oracles and the deliberate breaks** (section 4).
3. **Measurement and documentation.** On the laptop server: the first table of section 5 again, up to 8 elements in each
   type; the filter-order plan's cases e and f (`sql_costs_part_nine`, 1.78 and 1.61 times as long as with the call
   first); and section 5's whole queries at 1,000,000 rows, as part ten of `src/sql/tests/costs.rs`, with a value that
   is always the first written among them.
   - *Gate, yours:* `SEARCHED_FROM` as measured there, and whether to go on if a case is slower by more than 2%.

**Documentation**, in step 3:

- `docs/client/sql.md`: one sentence where the limit of 64 ranges is given: an `IN` of constants left in the filter is
  searched, not compared element by element, so its length costs little. Section 5.6 stands: which elements are
  compared is not promised, and constants raise nothing.
- `.claude/rules/sql.md`: `List`, that a change drops its sets, and that a new way to change a list must; this plan in
  its `paths`.
- `AGENTS.md`, and `docs/remaining_work.md`: the entry closed, with "What the rule costs" beside it brought up to date,
  and section 7 entered.

## 7. Later

Entered in `docs/remaining_work.md`, section 8, "What the `IN` list's plan leaves".

- **Rows**: `(a, b) IN ((1, 2), ...)`. `RowSet` would serve, but the elements of one position may compare in different
  ways from row to row, so it needs a group for each combination.
- **A list of constants and a few others** (`x IN (1, 2, ..., y)`): search the constants, then take the others in turn.
  The constants written after one that can fail must still wait for it, or an error goes missing.
- **More than 64 points through an index.** `id IN (100 constants)` walked 200,000 rows for 100 of them (201 ms
  searched). The limit is the index-picking plan's assumption 10, and this plan leaves it. It is likely the larger gain
  for such a query.
- **Keys for TEXT**: a `nocase` search still folds both sides at every comparison.

## 8. What I checked

- **Read**: `eval::in_list`, `Set`, `order` and `integer_against_real`; `Binder::in_list`, `by` and `fold`; every use of
  `Bound::In` outside the tests; `Bound::parts_mut`, `placed`, `moved` and `folded`; `conditions::one_column`;
  `index::MAX_RANGES`; `exec::keeps`. The executor evaluates a filter by reference and clones none.
- **A plan is made for each run** with its parameters' values in it, so no sorted list outlives them.
- **No estimate prices an `IN` of constants** (`conjunct_cost` is not zero only for a subquery), so no plan can move.
- **SQLite 3.50.4**: its program for `a IN (5, 3, 9, 1)`, and the same answers with a NULL in the list, `IN` and `NOT IN`.
- **Not checked**: anything on the laptop server; a long list whose sort runs past a statement's time limit, which the
  sort does not look at (10,000 texts took 3.8 ms).

## Assumptions

**Confirmed by you as written**, all eight, on 22 December 2026. Each with its other choice:

1. **Sorted at the first row that needs it** (section 3). *Other choice:* when the plan is made, as the entry says, by a
   pass over the finished plan, which sorts lists no row reaches and needs a rule for elements of two types.
2. **`Set` reused, one for each `By`** (section 2). *Other choices:* positions into the list, sorted, which copy no value
   but need a search of their own; or a hash table, faster on long lists, which needs a key for each collation.
3. **Lists of constants alone.** *Other choice:* the constants of a mixed list too (section 7).
4. **One value, not rows.** *Other choice:* rows in this plan, as a step of its own.
5. **From 4 elements**, decided again at the gate. *Other choices:* from 3, or every list, one number less to explain
   and 1 to 3 ns slower at a single element.
6. **`EXPLAIN` says nothing of it.** *Other choice:* a mark on a filter's `IN` that is searched.
7. **The sorted copy is not counted in a statement's memory**, as the plan is not. *Other choice:* counted.
8. **No switch in `Choices`**, only the number a test sets, since no plan differs. *Other choice:* a switch, as the
   filter's order has.

## Implementation notes

**Step 1: the list and its search** (22 December 2026), sections 2 and 3. `src/sql/expr/list.rs`, new: `List`, `Searched`,
`SEARCHED_FROM` and the number a test sets (`SEARCHED_FROM_AT`, `searching_from`). `Bound::In` holds `Box<List>`, and
`eval::in_list` searches after its look at an empty list and a NULL operand. What section 2 left open:

- **The elements are private to `list.rs`**, read through `Deref` to a slice and changed through `List::iter_mut` alone, so
  that the compiler finds a new way to change them.
- **The length is looked at before the sets are**, in `in_list`, so a short list never makes them. A list with an element
  that is not a constant keeps `None` within, and is not walked again.
- **NULLs are passed over** where the types under one `By` are compared: a written NULL shares its `By` with the values.
- **A set that misses does not end the search**, a NULL in it or not: `r IN (NULL, 1, 1.5, 2)` over a REAL has the NULL and
  the 1.5 in one set and the 1 and the 2 in the other.
- **Two counts for the tests**, the lists sorted and the values searched for (`LISTS_SORTED`, `VALUES_SEARCHED`), so that no
  test passes by comparing the turn with the turn.

Tests: `src/sql/expr/list/tests.rs` (6: the sets, what has none, the drop, the edges, random lists both ways) and
`src/sql/tests/in_list.rs` (5: from 4 constants, the untyped operand, the rewrites, parameters, and a list sorted once a
statement under a correlated subquery, a join's `ON`, a `HAVING`, a select item and an `UPDATE`); the scripts of section 4.
`depth` has the chain of `IN`s, 127 tall, each with 4 constants; 11 runs passed on 448 KiB, no shape left
out. That includes the shape `.claude/rules/sql.md` gives as overflowing there ("an alias of a chain of `+` in an ON's
chain"), which now passes; no run without this plan was made to say whether it is the cause. 384 KiB overflows, in "subqueries
nested, two candidates each".
`server/` builds and its tests pass.

**Step 2: the oracles and the breaks** (22 December 2026). `model::SearchHalf` has one statement in two of `model`,
`oracle` and `write_model` search every list of constants. In the default seeds 354 values were searched for in `model`,
9,786 in `oracle` and 19 in `write_model`, whose lists an index mostly answers.

**A departure from section 4**: `model`'s generator writes long lists (4 to 12, one in four with an element that is any
expression) only in those three tests. Written for every oracle that shares the generator, they moved every later
statement drawn: two coverage floors failed (`sub_oracle`, `union_oracle`), and `group_oracle` failed on a statement with
no `IN`, by a gap of its own. Where a `DISTINCT` is proved away it takes the reference with no window, which may fail
where `LIMIT 0` evaluates nothing. That gap is left as it was; no seed in use reaches it.

The breaks, section 4's five and one more, each in a copy of the tree, each seen to fail:

| Break | Named tests that failed, among others |
| --- | --- |
| One set for every `By` | `a_set_for_each_way_of_comparing`, `the_edges` |
| A NULL in the list forgotten | `a_null_in_one_set_and_the_value_in_another`, `sqltest::logic` |
| The sets kept across a change | `a_change_drops_the_sets_and_a_clone_has_none`, alone |
| The search before the look at a NULL `x` | `searched_from_four_constants`, `sorted_once_a_statement`, `a_search_gives_what_the_elements_give_in_turn` |
| The look at a NULL `x` taken away | The same, and `sqltest::logic`, `the_layer_agrees_with_a_reference` |
| `NOT IN` not negated | `the_edges`, `sqltest::logic`, `the_layer_agrees_with_a_reference` |

**Step 3: the measurement** (22 December 2026), on the laptop server, a release build of the tests, both ways in one
binary (`sql_costs_part_ten` of `src/sql/tests/costs.rs`, new; `~/db_work/in-list.sh`, results in `results/in-list/`).
The tests' count of values searched for is in the search's time here and in no other build's.

*One evaluation*, ns, in turn and searched: a value found on average, one not found, and the first written.

| Elements | INTEGER found | not found | first | TEXT `binary` found | not found | first | TEXT `nocase` found | not found | first |
| ---: | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| 1 | 25, 31 | 25, 32 | 25, 31 | 33, 39 | 37, 44 | 33, 39 | 52, 59 | 48, 56 | 52, 59 |
| 2 | 31, 36 | 37, 37 | 25, 41 | 44, 49 | 58, 54 | 32, 58 | 69, 75 | 81, 72 | 51, 91 |
| 3 | 37, 38 | 50, 41 | 25, 41 | 55, 53 | 79, 63 | 32, 59 | 88, 80 | 117, 87 | 52, 91 |
| 4 | 47, 41 | 62, 44 | 25, 50 | 70, 59 | 103, 67 | 32, 76 | 109, 96 | 157, 102 | 51, 121 |
| 5 | 57, 43 | 75, 49 | 25, 50 | 86, 63 | 126, 77 | 34, 77 | 125, 102 | 185, 110 | 52, 122 |
| 6 | 63, 44 | 88, 50 | 25, 50 | 94, 66 | 147, 78 | 33, 77 | 143, 110 | 231, 123 | 52, 122 |
| 7 | 71, 45 | 108, 55 | 25, 50 | 109, 68 | 174, 82 | 34, 77 | 162, 114 | 274, 134 | 52, 122 |
| 8 | 78, 48 | 121, 53 | 25, 61 | 113, 73 | 186, 89 | 32, 98 | 183, 121 | 305, 134 | 51, 153 |
| 100 | 660, 110 | 1,289, 129 | 25, 100 | 1,157, 170 | 2,270, 202 | 33, 160 | 1,780, 235 | 3,485, 273 | 51, 251 |

INTEGERs in a list of REALs are as INTEGERs. At 3 a value found is about even for INTEGERs and one not found gains; from
4 both gain in every type.

*Whole queries* over 1,000,000 rows, the least of 7 rounds (a, b, j and k: of 21, run again), ms:

| Filter | In turn | Searched | Least, median |
| --- | ---: | ---: | --- |
| a: no `IN` | 765 | 764 | 0.998, 1.002 |
| b: 2 INTEGERs, none found (in turn both ways) | 748 | 742 | 0.992, 0.991 |
| c: 4, none found | 830 | 797 | 0.961, 0.976 |
| d: 10 | 943 | 812 | 0.861, 0.874 |
| e: 100 | 2,191 | 904 | 0.413, 0.414 |
| f: 1,000 | 13,747 | 911 | 0.066, 0.068 |
| g: 100 INTEGERs, every row found | 1,555 | 977 | 0.628, 0.621 |
| h: 100 INTEGERs on the key | 2,135 | 868 | 0.406, 0.404 |
| i: 100 TEXTs, none found | 3,106 | 1,063 | 0.342, 0.339 |
| j: 4 INTEGERs, always the first written | 866 | 903 | **1.043, 1.031** |
| k: 100 INTEGERs, always the first written | 877 | 972 | **1.108, 1.114** |

a and b do the same work both ways, so they show the noise, some 1%. j first gave 0.983 and 1.031 over 7 rounds.

*The filter-order plan's cases* (part nine, 7 rounds), the order evaluated over the order written: e 1.21, 1.21 (1.78,
1.68 before this plan) and f 1.14, 1.11 (1.61, 1.56).

*Gate, yours*: two cases are slower by more than 2%, j and k, the one case section 5 says loses at any length: every row
holding the value written first.

**The gate, decided by you** (22 December 2026): **kept as built**, `SEARCHED_FROM` at 4. The other choice put to you, the
first element compared before the search, would take most of j's and k's loss away for one comparison more in every other
search. It was neither built nor measured, and is entered in `docs/remaining_work.md`.

**After the review** (22 December 2026), a review of the whole work by a sub-agent, which found no defect in the feature;
what it found in the tests, the measurement and the text was checked and fixed at your word:

- **The list copied through an equality was not tested.** `after_a_rewrite` wrote the list on the join's first table, where
  no copy is made. It is written on the later one now, and the test asks for the filter on both tables and 2 lists sorted.
- **The fourth break was not the one described**: the look at a NULL `x` had been taken away, not put after the search. Run
  again as described, the answers stay right, since a set answers NULL for a NULL and a list of two types has no sets; the
  counts of lists sorted and values searched for are what fail. The table above has both.
- **"None found" flattered the search**: every value of those lists is below every `x`, so a search takes the same steps for
  every row, which a processor predicts. Four cases more (l to o), the values spread over `x`, on the laptop server (15
  rounds at 4 and 10 elements, 3 at 100 and 1,000), least and median, searched over in turn:

  | Elements | None found | Spread |
  | ---: | --- | --- |
  | none (no `IN`, the noise) | 1.011, 1.017 | |
  | 4 | 0.978, 0.984 | 0.995, 0.970 |
  | 10 | 0.895, 0.892 | 0.913, 0.922 |
  | 100 | 0.426, 0.418 | 0.424, 0.420 |
  | 1,000 | 0.066, 0.068 (step 3's) | 0.069, 0.070 |

  At 4 elements a whole query gains little, within the noise, and does not lose; from 10 the gain is clear. The gate's
  decision stands.
- **The tests' settings are put back by a guard** (`model::SearchHalf`, `searching_from`), after a panic too.
- **Text**: the rustdoc of `conditions::one_column`, and three places of `docs/remaining_work.md`.

`write_model`'s few searches (19) were left as they are: an index answers most of its lists.
