# SQL Test Coverage Gap Report

Audit of both the declarative script suite (`sqltests/`) and the Rust unit/oracle test suite (`src/sql/tests/`) against the currently supported SQL layer (`src/sql/`, `docs/client/sql.md`), as of 3 December 2026.

Every gap and example query below uses **only** SQL features currently supported by `db::sql` (every `SELECT` has a `FROM`, `HAVING` appears only with `GROUP BY` or a select-item aggregate, no `CASE`, `FULL JOIN`, `REGEXP`, `CREATE TABLE ... DEFAULT`, `ALTER TABLE ... RENAME`, `EXPLAIN ANALYZE`, or positional `ORDER BY`/`GROUP BY`).

Findings are split into:
- **Part 1: True Coverage Gaps** — untested deterministically in *both* `sqltests/` and `src/sql/tests/`.
- **Part 2: `sqltests/`-Only & Bypassed-Plan Gaps** — covered in Rust tests (or present in `sqltests/` where a newer planner pass or missing `ANALYZE` causes the test to bypass the intended path), but absent or ineffective in `sqltests/`.

---

## Part 1: True Coverage Gaps (Untested Everywhere)

### 1. Expressions, Types, Functions, Casts, Logic, Collations, Parameters & Names

1. **Scalar `BETWEEN` and `IN (list)` short-circuiting & error order** (`src/sql/expr/eval.rs:876-934`)
   - `between` skips `high` iff `x >= low` is `FALSE`, but **does** evaluate `high` when `x` or `low` is `NULL`.
   - `in_list` evaluates nothing for `IN ()` (not even `x`), skips list elements when `x` is `NULL`, stops at the first match, and continues past `NULL` list elements.
   - Only truth values (not failing operands) are tested deterministically in `sqltests/logic/between-in.sqltest`.
   ```sql
   SELECT 1 BETWEEN 2 AND 1 / 0, 1 NOT BETWEEN 2 AND 1 / 0 FROM t; -- FALSE, TRUE
   SELECT NULL BETWEEN 1 AND 1 / 0 FROM t;                         -- Evaluation("division by zero")
   SELECT 1 BETWEEN NULL AND 1 / 0 FROM t;                         -- Evaluation("division by zero")
   SELECT (1 / 0) IN (), (1 / 0) NOT IN () FROM t;                 -- FALSE, TRUE
   SELECT NULL IN (1 / 0), NULL NOT IN (1 / 0) FROM t;             -- NULL, NULL
   SELECT 1 IN (1, 1 / 0), 1 NOT IN (1, 1 / 0) FROM t;             -- TRUE, FALSE
   SELECT 2 IN (NULL, 1 / 0) FROM t;                               -- Evaluation("division by zero")
   ```

2. **Row `BETWEEN` lazy operand caching & Row `IN` NULL-element evaluation order** (`src/sql/expr/eval.rs:1284-1388`)
   - `row_between` caches `operand[i]` lazily and skips `operand[1]` if pair 0 settles both bounds; when `lower` is `NULL`, `upper` can still short-circuit to `FALSE`.
   - Unlike scalar `IN`, `row_in` continues past a `NULL` in pair 0 and still evaluates list elements for `(NULL, NULL)`.
   - `src/sql/tests/rows.rs:484-516` omits these four cases.
   ```sql
   SELECT (2, 1 / 0) BETWEEN (1, 2) AND (3, 4) FROM t;     -- TRUE (operand[1] never evaluated)
   SELECT (1, NULL) BETWEEN (1, 2) AND (0, 1 / 0) FROM t;  -- FALSE (upper decides at pair 0)
   SELECT (1, 2) IN ((NULL, 1 / 0)) FROM t;                -- Evaluation("division by zero")
   SELECT (NULL, NULL) IN ((1 / 0, 1)) FROM t;             -- Evaluation("division by zero")
   ```

3. **`LIKE` multi-byte UTF-8 `ESCAPE`, `ESCAPE '_'`, `COLLATE` on `ESCAPE`, `NULL LIKE <error>`, and custom collations** (`src/sql/expr/like.rs:74-128`, `src/sql/expr/bind.rs:1843-1851`, `src/sql/expr/eval.rs:1121-1131`)
   - `ESCAPE` validates by Unicode scalar value (`'é'`, `'😀'` valid; combining `'e\u{301}'` invalid), checks escape before `'_'`, evaluates all three operands before returning `NULL` for a `NULL` left-hand side, and validates but ignores `COLLATE` on `ESCAPE`. Custom collations via `Db::with_collations` have no `LIKE` test.
   ```sql
   SELECT '50%' LIKE '50é%' ESCAPE 'é', 'a_' LIKE 'a😀_' ESCAPE '😀' FROM t; -- TRUE, TRUE
   SELECT 'a_' LIKE 'a__' ESCAPE '_', 'ab' LIKE 'a__' ESCAPE '_' FROM t;     -- TRUE, FALSE
   SELECT NULL LIKE CAST(1 / 0 AS TEXT) FROM t;                              -- Evaluation("division by zero")
   SELECT NULL LIKE 'a' ESCAPE CAST(1 / 0 AS TEXT) FROM t;                   -- Evaluation("division by zero")
   SELECT b COLLATE binary LIKE 'A%' ESCAPE '!' COLLATE nocase FROM l;       -- no collation conflict
   SELECT b LIKE 'a' ESCAPE '!' COLLATE nope FROM l;                         -- Name(NoCollation, "nope")
   ```

4. **Text functions ignoring column `COLLATE nocase` & result collation stripping in `coalesce`/`nullif`** (`src/sql/expr/text.rs:113-161`, `src/sql/expr/bind.rs:1751`)
   - `trim`, `ltrim`, `rtrim`, `replace`, and `instr` on a `COLLATE nocase` column are never tested; neither is `coalesce(n, m) = 'a'` (two `nocase` columns) or `nullif(n, 'z') = 'a'` verifying stripped (`binary`) result collation.
   ```sql
   -- n, m are TEXT COLLATE nocase holding 'Ann', 'ann'
   SELECT trim(n, 'a'), ltrim(n, 'a'), rtrim(n, 'N'), replace(n, 'a', 'X'), instr(n, 'a') FROM t;
   SELECT id FROM c WHERE coalesce(n, m) = 'a';
   SELECT id FROM c WHERE nullif(n, 'z') = 'a';
   ```

5. **`nullif` edge cases** (`src/sql/expr/bind.rs:1725-1729`, `src/sql/expr/eval.rs:1091-1104`)
   - Untested: `nullif(REAL, INTEGER)` (result type `REAL`), special REALs (`nullif(-0.0, 0.0)` -> `-0.0`, `nullif(-0.0, 0)` -> `-0.0`, `nullif(NaN, NaN)` -> `NULL`), two conflicting written collations (`nullif(s COLLATE nocase, s COLLATE binary)` -> `Invalid` at `binary`), and `nullif` on a handle missing `"nocase"`.
   ```sql
   SELECT nullif(1.0, 1), nullif(-0.0, 0), nullif(9007199254740992.0, 9007199254740993) FROM one;
   SELECT nullif(s COLLATE nocase, s COLLATE binary) FROM v; -- Invalid at `binary`
   ```

6. **`COLLATE` edge cases & interactions** (`src/sql/expr/bind.rs:1572-1634`)
   - Untested: `NULL COLLATE nocase` typing an untyped `NULL` as `TEXT` (`NULL COLLATE nocase = 1` -> `Type`, `NULL COLLATE nocase = 'a' COLLATE binary` -> `Invalid`), `1 COLLATE nope` checking type before collation (`Type`, not `NoCollation`), quoted `"nocase"` / `"NOCASE"` in expression `COLLATE`, alias-carried `COLLATE` in `WHERE`/`GROUP BY`/`HAVING`/`ON`, deterministic execution of mixed-collation `BETWEEN`/`IN`, and conflicting written collations in `BETWEEN`/`IN`/row comparisons.
   ```sql
   SELECT NULL COLLATE nocase = 1 FROM c;                              -- Type(TEXT, INTEGER)
   SELECT 1 COLLATE nope FROM c;                                       -- Type("`COLLATE` takes TEXT")
   SELECT b FROM c WHERE b COLLATE "nocase" = 'A';                     -- matches; "NOCASE" -> NoCollation
   SELECT b COLLATE nocase AS k FROM c WHERE k = 'A';                  -- matches
   SELECT b FROM c WHERE b BETWEEN 'A' COLLATE nocase AND 'B' COLLATE binary;
   SELECT b FROM c WHERE b IN ('A' COLLATE nocase, 'B' COLLATE binary);
   SELECT id FROM f WHERE (s COLLATE nocase, i) = (s COLLATE binary, 1); -- Invalid at `binary`
   ```

7. **`CAST` edge cases** (`src/sql/expr/cast.rs:40-129`)
   - Untested branches: `CAST('-9223372036854775809' AS INTEGER)`, `CAST('-0' AS INTEGER/REAL)`, `CAST('-1e-400' AS REAL)` (`-0.0`), `CAST('5e-324' AS REAL)` / `CAST(5e-324 AS BOOLEAN)`, `CAST('1.2.3' / '1e2e3' / '1 ' / '-1e999' / '-inf' AS REAL)` rejections, `CAST(-0.0 AS INTEGER)` (`0`), `CAST(-1.0/0.0 AS INTEGER)` and `CAST(-9223372036854777856.0 AS INTEGER)` rejections, `CAST(-NaN AS TEXT/BOOLEAN/INTEGER)`, multi-byte valid (`x'c3a9'`, `x'f09f9880'`) and truncated/surrogate/overlong invalid (`x'c3'`, `x'eda080'`, `x'c080'`) `BLOB -> TEXT`, and failing constant cast on an empty table (`SELECT CAST('abc' AS INTEGER) FROM empty` -> 0 rows).

8. **REAL arithmetic & subnormal comparison edge values** (`src/sql/expr/eval.rs:841-873,975-1009`)
   - Subnormals (`0` vs `5e-324` and `-5e-324`), `1.0 / -0.0` (`-inf`), `-(-0.0)` (`0.0`), `-0.0 + -0.0` (`-0.0`) vs `-0.0 + 0.0` (`0.0`), `inf - inf` and `0.0 * inf` (`NaN`), unary `-` flipping `+NaN` to `-NaN`, and `9007199254740993 + 0.0 = 9007199254740992.0` vs exact `9007199254740993 = 9007199254740992.0`.

9. **Bind parameter edge cases** (`src/sql/params.rs:77-118`)
   - Case sensitivity of named parameters (`:a` vs `:A`), `CAST(? AS ...)` (typing an untyped `NULL` param, valid cast, `Type` error, `Evaluation` error), succeeding `LIKE ? ESCAPE ?` and `ESCAPE ?` with `NULL`, and mixing bare `?` in `SELECT` with `?N` in a `FROM` subquery and another `?` in `WHERE` (stresses text-order `largest` numbering across out-of-order planning).
   ```sql
   -- @params 10, 20, 1, 100
   SELECT u.x + ?, ?2 FROM (SELECT x FROM one WHERE x = ?3) u WHERE u.x < ?;
   ```

10. **Name resolution & error-precedence edge cases** (`src/sql/expr/bind.rs:1012-1015`)
    - Executing (not just `@parse`ing) quoted reserved words/spaces/escaped quotes (`"order"."select"`, `"a""b"`), executing Unicode table/column/alias names (ASCII-only case folding on `größe` vs `GRÖßE`), `ORDER BY sum(n)` on an aggregate alias (`Invalid`), qualified alias refusal in `WHERE` (`WHERE people.x = 1` -> `NoColumn`), exact-first alias matching in `WHERE`, and left-to-right `Type`-before-`NoColumn` precedence in binary ops / `BETWEEN` / `IN` (`'a' + nope`, `1 BETWEEN 'a' AND nope`).

11. **`MAX_TEXT` (16 MiB) byte-length & shrink boundaries** (`src/sql/expr/text.rs:24-33,139-175`)
    - `src/sql/tests/functions.rs:614-709` only tests ASCII `'a'`. Untested: multi-byte UTF-8 at exact 16 MiB (`"é".repeat(MAX_TEXT / 2)`), `replace(text_past, '', 'x')` (empty-`from` early return checked by `eval::within`), shrinking an oversized input back within limit (`replace(text_past, 'a', '')`, `trim(text_past, 'a')`), `ltrim`/`rtrim` on `text_past`, and an oversized constant expression on an empty table.

12. **`Bound::refuses`, `Bound::fails`, `Bound::same`, and `Bound::alike` branch gaps** (`src/sql/expr.rs:994-1519`)
    - `Bound::refuses`: `LIKE ... ESCAPE s` (NULL in escape), `Refusal::NotTrue` vs `Refusal::Null` under `NOT` and `IS FALSE` (`NOT (a IN ())`, `NOT (b BETWEEN a AND 3)`, `(a = 1 AND b = 2) IS FALSE`, `NOT (a IS NOT NULL)`, `NOT (a IN (SELECT ...))`, `NOT (a > ANY (SELECT ...))`).
    - `Bound::fails`: `Bound::Outer`, `RowForm::Between`, `(a / b = 1) IS TRUE`, `(a / b) IN ()`.
    - `Bound::same` / `Bound::alike`: `Between`/`In` and `RowForm::*` differing only in `By` (collation), `negated`, `op`, `all`, or row length.

---

### 2. Schema (`ALTER TABLE`, `CREATE`/`DROP`), `ANALYZE`, `system.*`, Concurrency & `src/bin/sql.rs`

13. **`ALTER TABLE` interactions with joins, subqueries, aggregates, `DISTINCT`, `UNION`, indexes, `ANALYZE`, and large values** (`src/sql/plan/schema.rs:120-184`)
    - Existing tests (`src/sql/tests/alter_table.rs`, `sqltests/schema/alter-table.sqltest`) only run single-table `SELECT`/`INSERT` and one `UPDATE`. Untested everywhere:
      - Joins (inner/outer, lookup & keyed hold) and subqueries (`EXISTS`, `IN`, scalar, `FROM`) over an altered table (including `COLLATE nocase` added columns and `SELECT *` after `DROP`/`ADD`).
      - `GROUP BY`, aggregates (`count(opt)` vs `count(*)`), `HAVING`, `DISTINCT`, `UNION`, and index-answered aggregates / index-only reads on an added column.
      - `CREATE UNIQUE INDEX` on an added column with non-NULL fill over ≥2 existing rows (`Db Duplicate`) vs NULL fill (succeeds).
      - `UPDATE` and `DELETE` filtering or modifying an indexed added column (and after `DROP` + re-`ADD` of the same name with a different type, or after `DROP` shifts an existing index's column position).
      - Same-tx `ALTER TABLE ADD` + `CREATE INDEX` on a committed base table (allowed; no row writes).
      - Re-running `ANALYZE` *after* `ALTER TABLE ADD` + indexing the added column and *after* `ALTER TABLE DROP` before an indexed column.
      - Dropping a column with >255-byte large values, or inserting >255-byte values into an added column.
      - `CONSTRAINT name` before `NOT NULL` / `COLLATE` / `DEFAULT` in `ALTER TABLE ADD`; succeeding `ADD`/`DROP` on an empty table; rollback of `ALTER TABLE`; `Db BadDefinition` for >255-byte column name or 4,024-slot exhaustion via `ALTER TABLE`.
    ```sql
    CREATE TABLE t (id INTEGER PRIMARY KEY, dead TEXT, v INTEGER);
    INSERT INTO t VALUES (1, 'x', 10), (2, 'y', 20);
    ALTER TABLE t DROP dead;
    ALTER TABLE t ADD tag TEXT CONSTRAINT cc COLLATE nocase CONSTRAINT nn NOT NULL CONSTRAINT df DEFAULT 'Init';
    ALTER TABLE t ADD opt INTEGER;
    -- (@commit)
    CREATE UNIQUE INDEX t_tag_u ON t (tag); -- Db Duplicate (both old rows have 'Init')
    CREATE UNIQUE INDEX t_opt_u ON t (opt); -- succeeds (both old rows have NULL)
    CREATE INDEX t_tag ON t (tag);
    ANALYZE t;
    SELECT tag, count(*), count(opt), sum(v) FROM t GROUP BY tag ORDER BY tag;
    ```

14. **Composite `PRIMARY KEY (a, b)` & `UNIQUE (a, b)` write enforcement & NULL distinctness**
    - Schema tests check `system.indexes` for composite keys, but neither `sqltests/` nor `src/sql/tests/` inserts/updates rows against composite PK/UNIQUE keys to verify:
      - `NOT NULL` on every column of a composite PK;
      - Partial-NULL uniqueness in composite `UNIQUE (a, b)` (multiple `(1, NULL)` and `(NULL, NULL)` allowed);
      - `Duplicate` / `DuplicateRows` with mixed `INTEGER` + `TEXT COLLATE nocase`;
      - Atomic composite key shifts and row swaps (`UPDATE cpk SET (a, b) = (b, a)`).

15. **`CREATE`/`DROP` table & index edge cases** (`src/sql/plan/schema.rs:79-85`, `src/model/tables/handle.rs:773-779`)
    - Same-tx `DROP TABLE t; CREATE TABLE t (<different schema>); INSERT INTO t ...` verifying no stale rows/indexes.
    - `CREATE TABLE IF NOT EXISTS t (a INTEGER CONSTRAINT k UNIQUE, b INTEGER CONSTRAINT k UNIQUE)` when `t` already exists (returns `Node::Nothing` before `name_keys` checks constraint names).
    - `CREATE INDEX <256-byte-name> ON t (a)` -> `Db BadDefinition`.
    - `CREATE [UNIQUE] INDEX` over existing rows holding >255-byte TEXT/BLOB values sharing a 255-byte prefix.
    - `CREATE INDEX i ON t (a); DROP INDEX i; INSERT INTO t VALUES (1);` in one tx (dropping the newly built index clears `built`, lifting `BuildWithRows`).
    - Non-empty `DELETE` followed by `CREATE INDEX` in the same tx (`BuildWithRows`).

16. **`ANALYZE` data edge cases & `system.statistics` queries** (`src/sql/system.rs`)
    - `ANALYZE` on: an all-NULL indexed column (`value_count = 1`), a 3-column index `(a, b, c)`, a populated indexless table, REALs with `-0.0`/`0.0`/`NaN`/`NaN` (`value_count = 3`), >255-byte values sharing a 255-byte prefix, after `UPDATE` (changed cardinality, same row count), after `DELETE` emptying the table, and contextual table name `ANALYZE analyze` / `ANALYZE "My Table"`.
    - `system.statistics` is never queried in joins, subqueries, aggregates, `ORDER BY`, `LIMIT`, `DISTINCT`, or `UNION` (it is the only system table with nullable columns).
    ```sql
    SELECT t.name, s.row_count FROM system.tables t
        LEFT JOIN system.statistics s ON s.table_name = t.name AND s.index_name IS NULL
        WHERE t.schema = '' ORDER BY t.name;
    SELECT table_name, count(*), count(index_name), max(value_count) FROM system.statistics
        GROUP BY table_name ORDER BY table_name;
    ```

17. **Concurrency, rollback & snapshot-isolation gaps** (`src/model/tables/merge.rs`)
    - **Concurrent `ANALYZE`** (completely untested): `ANALYZE` vs `ANALYZE` (newer stats win), `ANALYZE` vs DML, `ANALYZE` vs `DROP TABLE` (no orphan row), `ANALYZE` vs `ALTER TABLE`/`CREATE INDEX`.
    - **Concurrent `ALTER TABLE`**: `ALTER` vs `UPDATE`/`DELETE` (both orders: `ALTER`-first rejects DML; DML-first merges with `ALTER ADD`), `DROP TABLE` vs `ALTER TABLE`, `ALTER DROP b` vs `CREATE INDEX (b)`, `CREATE INDEX` vs `ALTER ADD`.
    - **Concurrent `CREATE INDEX` / `DROP INDEX` vs writes on the *same* table**: `INSERT`/`UPDATE`/`DELETE` committed first + `CREATE INDEX` (merges via catch-up; `CREATE UNIQUE INDEX` rejects `constraint` if catch-up hits a duplicate!), `CREATE/DROP INDEX` committed first + DML (rejects `serialization`), DML committed first + `DROP INDEX` (merges).
    - **Concurrent `DROP TABLE`**: DML-first vs `DROP TABLE` (`serialization t row 0`), `DROP TABLE`-first vs `UPDATE`/`DELETE`, `DROP TABLE` vs `DROP TABLE`.
    - **Concurrent writes**: `INSERT INTO u SELECT ... FROM s` (source query un-guarded per `docs/client/sql.md:3425`), `UPDATE` vs `UPDATE` unique conflict, `COLLATE nocase` unique conflict (`'Ann'` vs `'ANN'`), concurrent `NULL` inserts into a `UNIQUE` column (merges).
    - **Rollback & snapshot isolation**: rollback of `DROP TABLE`, `DROP INDEX`, `UPDATE`, `DELETE`, `ALTER TABLE`; DML snapshot isolation (open tx `B` unaffected by committed DML from `A`).

18. **`sql` CLI / shell (`src/bin/sql.rs`)**
    - Only 4 small unit tests exist. Untested: CLI arg parsing (`--partition`, unknown flags, missing dir, multiple statements), `render()` (`EXPLAIN`, singular `"1 row changed"` / `"(1 row)"`, schema `"ok"`), `failure()`/`caret()` on unspanned errors, `\r\n`, tabs, multi-line spans, and `Session::open`/`execute` (creating/reopening dir, UTF-8 BOM stdin, `--` comments, `\help`/`\exit`/unknown commands, exit codes 1 vs 2).

---

### 3. Data Writes (`INSERT`, `UPDATE`, `DELETE`)

19. **Write tail evaluation-order semantics** (`src/sql/exec.rs:449-459`, `src/sql/exec/order.rs:40-76`)
    - `src/sql/tests/limit.rs` tests evaluation order only for `SELECT`. Untested on writes:
      - `UPDATE ... SET b = 12 / a ORDER BY a DESC LIMIT 3` skipping a `SET` error (or multi-row row subquery) on rows outside the window, vs failing inside the window;
      - `DELETE ... WHERE 12 / a > 0 LIMIT 2` stopping before a failing `WHERE` row;
      - `LIMIT 0` on `UPDATE`/`DELETE` skipping errors in `WHERE`, `ORDER BY`, and `SET`.

20. **Advanced ordered-read paths on `UPDATE` & `DELETE`** (`src/sql/plan/write.rs:361-384`, `src/sql/exec/order.rs:157-282`)
    - `in_runs` (first keys held) on `UPDATE`/`DELETE` — zero tests.
    - `carried_on` on `UPDATE`/`DELETE` after keeping ≥1 row before hitting budget (`src/sql/tests/ordered.rs:393` gives up with `taken` empty).
    - Executing `made_in_order` on `UPDATE` and `DELETE` (`WHERE id IN (SELECT x FROM v) ORDER BY id DESC LIMIT 2 OFFSET 1`; `src/sql/tests/sub_picking.rs:518` only inspects the plan for `DELETE` and never runs it).

21. **`UPDATE` reading an index alone (`rows: none read` and `rows: a from the index`)** (`src/sql/plan/write.rs:193-203`)
    - Execution with 0-row-read assertions and `i64::MIN` / `NULL` prefix fallback (`entry_row`) is tested for `DELETE`, not `UPDATE`.
    ```sql
    UPDATE z SET note = 'x' WHERE a = 2;                                                  -- rows: none read
    UPDATE z SET note = coalesce(CAST(a AS TEXT), 'was-null') WHERE a <= 1 OR a IS NULL;  -- i64::MIN & NULL fallback
    ```

22. **Self-referencing correlated `EXISTS`/`NOT EXISTS` in `UPDATE` & `DELETE` (Halloween)**
    - All existing write `EXISTS` tests reference another table, and there are zero `UPDATE ... EXISTS` tests.
    ```sql
    DELETE FROM items WHERE EXISTS (SELECT 1 FROM items o WHERE o.grp = items.grp AND o.id <> items.id);
    UPDATE items SET val = 0 WHERE NOT EXISTS (SELECT 1 FROM items o WHERE o.grp = items.grp AND o.val > items.val);
    ```

23. **`INSERT` / `UPDATE` edge cases**
    - `INSERT INTO ... SELECT ... GROUP BY ... HAVING ...` (documented in `docs/client/sql.md:2074`, zero passing tests).
    - 0-row `INSERT INTO t SELECT ... WHERE FALSE` tested for `BuildWithRows` in both directions (`src/sql/tests/insert.rs:244` only tests 1-row `VALUES`).
    - `INSERT` / `UPDATE` of special REALs (`-0.0`, `0.0`, `1e308 * 10`, `-1e308 * 10`) on a `UNIQUE` REAL column, including swapping `-0.0` <-> `0.0`.
    - Multi-column `SET` edge cases: `UNION` as row subquery (`SET (c, d) = (SELECT ... UNION SELECT ...)`), two multi-column row-subquery assignments in one `UPDATE`, 0-row row subquery hitting `Db NotNull` on a `NOT NULL` column, and mid-batch evaluation error in `expr2` leaving the table unchanged.
    - Write `ORDER BY`/`LIMIT` edge cases: constant sort key dropped (`ORDER BY 'x' LIMIT 2`), explicit `COLLATE` overriding column collation (`ORDER BY name COLLATE binary LIMIT 2`), and parameters in write tails (`ORDER BY id LIMIT ? OFFSET ?`).
    - `INSERT ... VALUES` subquery edge cases: 0-row scalar subquery yielding `NULL` / `Db NotNull`, `EXISTS`/`IN` for a `BOOLEAN` column, and correlated reference refusal (`NoTable`/`NoColumn`).

---

### 4. Single-Table Queries, Condition Rewrites, New Reads, Ordering, Grouping & `UNION`

24. **Condition rewrite edge cases** (`src/sql/plan/conditions.rs:1921-2301`)
    - **`HAVING`-on-key pushdown with `Bound::Outer`**: `SELECT u.id, (SELECT count(*) FROM o GROUP BY o.user_id HAVING o.user_id = u.id) FROM u;` (plus `BETWEEN`/`IN` with `u.id`).
    - **`HAVING`-on-key boundaries**: `NOT BETWEEN` (moves), aliased bare column (moves) vs aliased expression (stays), mixed-collation `IN`/`BETWEEN` on a TEXT key (stays), bare BOOLEAN key `HAVING o` (stays).
    - **Equivalence-class inference**: mixed-collation `IN`/`BETWEEN` across a TEXT equality (must NOT copy) and outer inequality (`f.a = f.b AND f.b < x.id`, copies to `f.a`).
    - **Common-factor extraction**: nested `OR` inside an arm, duplicate identical operands in one vs all arms, same vs different `COLLATE` on a factor, and a failing factor leading 2 of 3 arms but second in arm 3 (must NOT factor).

25. **`Access::Merged` (`OR`/`AND` of multiple indexes) gaps** (`src/sql/plan/merged.rs:92-315`, `src/sql/exec.rs:845-861`)
    - `Access::Merged` combined with `LIMIT`/`OFFSET` (no `ORDER BY`), `ORDER BY` (no `LIMIT`), `SELECT DISTINCT`, `GROUP BY ... HAVING`, and `UPDATE`/`DELETE ... LIMIT`.
    - 3-way/4-way `AND` intersection and the `MERGED_INDEXES` (4) cap (4-arm `OR` merged vs 5-arm `OR` refused).
    - Family-disjointness guard (`WHERE a = b AND a = 1` must NOT become `all of:` on `m_a` and `m_b`) and `OR` arm containing a made read (`WHERE a = 1 OR b = (SELECT max(k) FROM j)` must NOT become `any of:`).
    - Same-index overlapping-range `OR` deduplication (`(x >= 1 AND x <= 5) OR (x >= 3 AND x <= 8)`) and `AND` empty-part early exit.

26. **`Access::Skipped` (skipping first index column) gaps** (`src/sql/plan/merged.rs:423-453`, `src/sql/plan/index.rs:499-501`)
    - Gate 2 trial skip chosen when a single-index read exists but costs `>= scan.cost`.
    - Skip pricing when column 0 lacks `entry_value` (`TEXT`/`BLOB`, adding `by_id` per hop), and refusing a 2-column-deep skip (`WHERE z = 3` on `(s, at, z)`).
    - `Access::Skipped` with row-value predicates on trailing columns (`WHERE (at, z) IN ((20, 3), (21, 4))`), `LIMIT`/`OFFSET` (no `ORDER BY`), `ORDER BY` (no `LIMIT`), `SELECT DISTINCT`, and `GROUP BY`.

27. **`As::alone` (index-only reads) execution gaps** (`src/sql/plan/block.rs:1103,1478-1487`, `src/sql/exec.rs:968-1083`, `src/sql/plan/index.rs:2421-2480`)
    - `SELECT DISTINCT` via `read_alone` is only `EXPLAIN`ed in `src/sql/tests/new_reads.rs:2313`, never executed (including `i64::MIN` / `NULL`).
    - `Access::Made` read alone with `alone.first == true` (`SELECT a FROM z WHERE a = (SELECT max(b) FROM z)`).
    - `read_alone` with `passed: Some(...)` (`carried_on` fallback onto an index read alone).
    - `alone_in_order` (no `LIMIT`) on nullable `BOOLEAN` (read alone in order) vs `REAL NOT NULL` (alone) vs nullable `REAL` (sorted), and point-fixed `BLOB` read alone (`WHERE x = x'01'`).

28. **Index-answered aggregates & `Group::hops` gaps** (`src/sql/plan/group.rs:163-571`, `src/sql/exec/group.rs:222-242`)
    - **`count(<NOT NULL col>)`** from index length / ranges (zero tests anywhere).
    - **`min(col)` `alone` hitting all-zeros prefix** (`i64::MIN` or `-NaN`, falling back to row-by-id lookup).
    - **`count(nullable_col)` over multiple `IN` ranges** on a composite index (`WHERE c IN (1, 2)`).
    - **Rejection boundaries of `group::answered`**: `COLLATE` override (`min(b COLLATE binary)`), `DISTINCT` inside `min`/`max`/`count`, `HAVING` reading a source column, `ordered` subquery blocking filtered end, and 2+ `min`/`max` with a shown column.
    - **Backwards hops with `LIMIT` AND a failing `HAVING`** (`src/sql/plan/group.rs:384` clearing `stop` so forward-order `HAVING` error still fires — `src/sql/tests/in_order.rs:2022` has no `LIMIT`).
    - **`SELECT DISTINCT` over `GROUP BY ... LIMIT` by hops** (`src/sql/plan/block.rs:1460` clearing `stop`).
    - **Pinned test of hops switching from a narrow index `(a)` to a wider index `(a, b)`**, and **`keyed_alone` hops with `HAVING`**.

29. **Ordering, `Runs`, `groups_in_order`, `DISTINCT`, Aggregates & `UNION` gaps**
    - **`in_runs` (`Runs`) carrying on after completing ≥1 run** (`run_began > 0` and non-empty `taken`/`passed` in `src/sql/exec/order.rs:357-366`); plus `Runs` with `DESC` held + `ASC` unheld (`ORDER BY a DESC, b ASC LIMIT 3`), `NULL` runs, `TEXT COLLATE nocase` runs, and runs exceeding `window.wanted()`.
    - **`made_in_order` giving up and calling `carried_on`** with `LIMIT 2 OFFSET 1` and a residual filter (`src/sql/tests/in_order.rs:611` finishes on row 1 with `LIMIT 1`).
    - **`SELECT DISTINCT` skipping a failing `ORDER BY` expression on a dropped duplicate row** (`SELECT DISTINCT a FROM t ORDER BY 10 / b` where duplicate row has `b = 0`).
    - **`groups_in_order` and `last first`** with constant `GROUP BY` keys skipped (`GROUP BY 'x', a`), `NULL` groups, and multi-key `GROUP BY a, b ORDER BY a DESC, b DESC` (`last first`) vs mixed `a DESC, b ASC` (must sort).
    - **Single `min`/`max` appearing ONLY in `ORDER BY`** deciding the shown row (`SELECT city, name FROM users GROUP BY city ORDER BY max(joined)`).
    - **Aggregate edge cases**: `sum(DISTINCT i)` avoiding `i64` overflow when `i64::MAX` repeats; `sum(r)` on `(-0.0, -0.0)` (`-0.0`) vs `(-0.0, 0.0)` (`0.0`); `count(DISTINCT r)` / `sum(DISTINCT r)` on duplicate `NaN`s; `GROUP BY` `sum` overflow in a group rejected by `HAVING` (still raises `integer overflow`); `SELECT DISTINCT count(*) FROM t GROUP BY g ORDER BY max(b)` with multiple distinct output rows verifying the *first* group's tie-breaking sort key is kept.
    - **`UNION` / `UNION ALL` gaps**:
      - `union::tails` pushdown blocked by subquery in sort-key item; propagating compound `ORDER BY ... COLLATE nocase` into arms; pushing tail into `GROUP BY`/`SELECT DISTINCT` arms; and pushing tail into a plain `UNION` proved `UNION ALL` by `proofs::compound`.
      - `HAVING` inside `UNION` arms (including `HAVING`-on-key pushdown inside an arm).
      - Zero-row first arm and all-zero-row compounds (with/without `ORDER BY` & `LIMIT`).
      - 4-arm mixed `UNION ALL ... UNION ... UNION ALL ORDER BY` exercising `sorted()`'s `seen.clear()` at `a == union.once` (`src/sql/exec/union.rs:97-107`).

---

### 5. Joins, Proofs, Ordered Joins & Costing

30. **`Operand::Known` with `Known::Own` (non-failing outer expression leaving `joining`)** (`src/sql/plan/index.rs:2007-2011`, `src/sql/plan/join.rs:1461-1464`, `src/sql/plan/block.rs:1271`)
    - Every existing outer-expression lookup uses arithmetic, a subquery, or `LIKE` (`leaves: false` -> `Known::Joining`). None exercises `Known::Own` (e.g., `q.flag = (p.x > 0)` or `q.flag = (p.x IS NOT NULL)`), which is the only path where `joining` drops the conjunct and `block.rs:1271` alone registers `p.x` as a named column.

31. **`Template::may_drop` keeping subsequent composite-index columns in `joining`** (`src/sql/plan/index.rs:2295-2299`)
    - Composite index `(a, b)` with `q.a = p.x + 1 AND q.b = p.y` (column 1 `may_drop`, so column 2 must stay in `joining` if column 1 falls back to a scan).

32. **`Form::Stem` (`LIKE` from outer row) with `ESCAPE`, invalid/NULL patterns, and non-constant escape** (`src/sql/plan/index.rs:2039-2053,2865-2889`)
    - Constant `ESCAPE '!'` in outer `LIKE` lookup; trailing-escape pattern (`'a!'`) falling back to scan and erroring only on non-empty inner table; `NULL` outer pattern (`Instance::Never`, 0 inner rows read); non-constant `ESCAPE p.esc` (must NOT become a `Stem` lookup).

33. **`Lookups` cache runtime boundaries** (`src/sql/exec/join.rs:65-90,1058-1084,1626-1688`)
    - >1,024 distinct repeated outer keys (`KEPT_LOOKUPS` cap spilling to `lookups.last`), outer TEXT key >1,024 bytes (`KEPT_BYTES` returning `None`), `gather` hitting `self.left` held-bytes limit, caching empty/NULL lookups (`Made::Nothing`) in `LEFT JOIN`, `LIMIT` interrupting a lookup mid-cursor so a repeated key does NOT reuse a partial entry, and 1-to-many kept lookup with both own `filter` and per-row `joining`.

34. **`Batch` lookup execution gaps** (`src/sql/exec/join.rs:645-944`, `src/sql/plan/join.rs:946-983`)
    - Executing 3-table joins with step 1 batched (followed by inner/left step 2) and with step 2 batched (`depth == 2`).
    - `RIGHT JOIN` batching: 1-table group (`u RIGHT JOIN o` -> batched) vs 2-table group (`a JOIN u RIGHT JOIN o` -> NOT batched).
    - `make_batch` error precedence without `LIMIT` (earlier row failing in `fills[g].before` superseding a later deferred error via `defers()`).
    - `Outcome::Nothing` (NULL outer key in batch) and `Outcome::Scan` with `scan_held: false`.

35. **Keyed hold (`Reading::Held` keyed) edge execution paths** (`src/sql/exec/join.rs:1201-1262`)
    - Failing outer key expression (`q.k = 10 / p.k` on empty vs non-empty `q`, and short-circuited by an earlier `FALSE` `joining` conjunct), held table with all-NULL keys (`places.first()` is `None`), and executing (not just `EXPLAIN`ing) a correlated scalar subquery as a keyed-hold value.

36. **Join `HAVING` on a `GROUP BY` key (must stay in `HAVING`)** (`src/sql/plan/block.rs:1389`)
    - Unlike single-table queries, a join's `HAVING` on a key is not moved to `WHERE`; untested everywhere (including verifying `having:` stays in `EXPLAIN` and aggregates still run on filtered-out groups).

37. **Greedy join ordering past `EXACT_TABLES` (= 8)** (`src/sql/plan/choose.rs:247,1807,1903-1926`)
    - `src/sql/tests/join_order.rs:288` only runs 9 empty tables with equal lengths and no predicates. Untested: 9-table inner join with unequal lengths & equality predicates actually reordering and executing on rows; 9-table join with mid-run `CROSS JOIN` (`may_place`); 10-table join with `ORDER BY ... LIMIT` hitting `order_from`'s greedy branch.

38. **System table self-joins & `RIGHT JOIN` with system tables**
    - No test runs an aliased self-join of a system table (`system.columns a JOIN system.columns b ...`) or a `RIGHT JOIN` with a system table (`users u RIGHT JOIN system.tables s ...`).

39. **Proofs (`src/sql/plan/proofs.rs`) & ordered joins (`src/sql/plan/ordering.rs`) subtle negative/cascading guards**
    - `dropped`: nullable `UNIQUE` index must NOT drop; wrong collation on `NOT NULL UNIQUE TEXT` must NOT drop; self-referencing `ON` (`p.user_id = p.user_id`) must NOT drop; cascading multi-round `dropped` (`a LEFT JOIN b LEFT JOIN c`); table read only in `count(p.bio)`, `HAVING`, or correlated subquery capture must NOT drop.
    - `inner`: `OR` in `WHERE` (`b.y > 100 OR a.x = 30` stays outer vs `b.y > 100 OR b.id = 1` becomes inner); failing `ON` conjunct reading no group member (`waits`); `kept.push(group.by)` under `LoopOrder::Given` on `a LEFT JOIN b RIGHT JOIN c`; cascading `LEFT` + `RIGHT` -> `INNER`.
    - `compound`: no-`GROUP BY` aggregate arms (`SELECT id, count(*) FROM empty WHERE id = 1 UNION SELECT id, count(*) FROM empty WHERE id = 2` must stay `UNION` — 1 `(NULL, 0)` row, not 2); outer-join arms whose `ON` bounds the column (must stay `UNION` due to NULLs); `Values::among` intersection (`id IN (1, 2) AND id IN (2, 3) UNION ... id = 1` -> `UNION ALL`); `Const(Value::Null)` staying `UNION`.
    - `shared`: `Kind::Quantified`, `Kind::RowIn`, `Kind::RowQuantified`, `Kind::Exists`, and uncorrelated subquery inside `Capture::Alias`.
    - Ordered joins: `second_list` hitting `MERGE_NODES` (64) / `MERGE_HEIGHT` (16) without a subquery; deterministic tests for ordered `Layout::crossed`, ordered `RIGHT JOIN` (`Segment::Outer`), and `chain_of` respecting `CROSS JOIN`.

---

### 6. Subqueries & `EXPLAIN` / `EXPLAIN ESTIMATE`

40. **`EXISTS` / `NOT EXISTS` with `GROUP BY` on an empty table**
    - Without `GROUP BY`, `EXISTS (SELECT count(*) FROM e)` is `TRUE` (tested); **with `GROUP BY`**, `EXISTS (SELECT v FROM e GROUP BY v)` is `FALSE` (untested everywhere).
    ```sql
    SELECT EXISTS (SELECT count(*) FROM e), EXISTS (SELECT v FROM e GROUP BY v),
           NOT EXISTS (SELECT v FROM e GROUP BY v)
    FROM a WHERE id = 1; -- TRUE, FALSE, TRUE
    ```

41. **`EXISTS` with `DISTINCT` or plain `UNION` + `OFFSET > 0` error boundary** (`src/sql/plan/proofs.rs:353-354`, `src/sql/plan/block.rs:817,859`)
    - `OFFSET 0` drops `DISTINCT`/`UNION` and `output`, so `1 / 0` succeeds; `OFFSET 1` keeps `output`, so `1 / 0` raises `Evaluation("division by zero")`.
    ```sql
    SELECT EXISTS (SELECT DISTINCT 1 / 0 FROM b LIMIT 1 OFFSET 0) FROM a WHERE id = 1; -- TRUE
    SELECT EXISTS (SELECT DISTINCT 1 / 0 FROM b LIMIT 1 OFFSET 1) FROM a WHERE id = 1; -- Evaluation("division by zero")
    SELECT EXISTS (SELECT 1 / 0 FROM b UNION SELECT y FROM b LIMIT 1 OFFSET 1) FROM a WHERE id = 1; -- Evaluation
    ```

42. **Short-circuiting subqueries in row-dependent `OR`, `BETWEEN` high bound, `IN` list, and correlated forms** (`src/sql/expr/eval.rs`)
    - Only `FALSE AND`, constant `TRUE OR`, `x > 100 AND`, and `coalesce` are tested. Note: `NULL IN ((SELECT y FROM b), 1)` (2+ elements so the parser makes an `InList` rather than `InSubquery`) tests `in_list` skipping the scalar subquery on `NULL`.
    ```sql
    SELECT id FROM a WHERE id = 1 AND (x = 10 OR x = (SELECT y FROM b)); -- 1
    SELECT id FROM a WHERE x BETWEEN 100 AND (SELECT y FROM b);          -- empty
    SELECT id FROM a WHERE id = 1 AND x IN (10, (SELECT y FROM b));      -- 1
    SELECT NULL IN ((SELECT y FROM b), 1) FROM a WHERE id = 1;           -- NULL (no >1 row error)
    SELECT id FROM a WHERE id = 2 AND (SELECT y FROM b WHERE b.a_id = a.id) = 300; -- skips id=1 (2 rows in b)
    ```

43. **Correlated subquery cache (`Runner::answers`) missing types, `nocase` sensitivity & forms** (`src/sql/exec/subquery.rs:93-145`)
    - `src/sql/tests/kept.rs` omits `Value::Boolean` and `Value::Blob` captured keys (including `BLOB` > `KEPT_BYTES`), `TEXT COLLATE nocase` captured values (`'a'` vs `'A'` must not collide in the cache when echoed or compared `COLLATE binary`), and cache-hit checks for correlated `NOT EXISTS`, `NOT IN`, `< ALL`, `= ALL`, `<> ANY`.

44. **`Subquery::edges` (quantified edges from index) untested paths** (`src/sql/plan/group.rs:611-669`, `src/sql/exec/subquery.rs:270-307`)
    - Untested: `= ALL` and `<> ANY` via `its edges from: index ...` (single value, 2+ values, NULLs, empty), `By::Numbers` (INTEGER vs indexed REAL and vice versa, incl. `-0.0`/`0.0`), collation mismatch rejecting `edges_read` (`'A' COLLATE binary < ALL (SELECT n FROM e)` on `nocase` index), multi-column prefix `(a, b, k)` with `WHERE a = 1 AND b = 2`, and `BLOB`/`BOOLEAN` indexed columns.

45. **Correlated subquery in `ORDER BY` referencing an outer aggregate alias**
    - Tested in `HAVING` only; untested in `ORDER BY`:
    ```sql
    SELECT country, count(*) AS n FROM users GROUP BY country
    ORDER BY (SELECT max(total) FROM orders WHERE total >= n * 3) DESC, country;
    ```

46. **Correlated row subquery `last` cache edge values & mid-scan >1-row error** (`src/sql/exec/subquery.rs:311-349`)
    - Consecutive outer rows with `-0.0` then `0.0`, `NULL` then `NULL`, `NaN` then `NaN`, and `'a'` then `'A'` (`nocase`) in `Runner::row`'s `last` cache; and a correlated row subquery succeeding on row 1 and failing with >1 row on row 2.

47. **Untested `EXPLAIN` and `EXPLAIN ESTIMATE` formatting & error paths** (`src/sql/explain.rs`)
    - `EXPLAIN UPDATE u SET (k, v) = (SELECT a, r FROM t WHERE t.id = u.id)` (`RowForm::Element` under `set:`).
    - `EXPLAIN` of `Form::Stem` with `ESCAPE` (`LIKE ... ESCAPE '...'`).
    - `EXPLAIN` of `kept by:` with multiple values, expressions (`Operand::Known`), `BETWEEN`, `IN`, or `LIKE` (`Form::Stem`).
    - `EXPLAIN` of `Form::Between` / `Form::In` made-read templates with mixed collations (`shared.is_none()`).
    - `EXPLAIN ESTIMATE` on: `FromIndex` (`count`/`min`/`max` from index), `Subquery::edges` (`its edges from:`), `Group::hops`, `Access::Skipped`, `batched` lookup, and error paths (`EXPLAIN ESTIMATE SELECT nope FROM t`, `EXPLAIN ESTIMATE COMMIT`, missing/unused parameter).
    - `Node::Analyze` with 0 tables (`analyze` with no `table:` line).

---

## Part 2: Notable `sqltests/`-Only & Bypassed-Plan Gaps

These behaviors are tested in Rust (`src/sql/tests/`), or have a `sqltests/` case that currently bypasses the intended execution path:

### High-Priority Bypassed / Stale `sqltests/` Cases
1. **Chain-ordered join test is stale** (`sqltests/explain/joins.sqltest:321-350`, `sqltests/joins/order.sqltest:199-213`): `a-chain-past-the-first-table` was overtaken by Stage 8's keyed holds on its 64-row setup and now plans `scan orders` + `hold customers (keyed by)` + `sort` instead of an ordered chain. `sqltests/` has zero active chain-ordered join coverage.
2. **Hops and skip scripts fall back immediately on unanalysed tables** (`sqltests/select/group-by.sqltest:292`, `sqltests/explain/groups.sqltest:229-260`, `sqltests/index/reads.sqltest:38`): `setup hops` and `setup tables` do not run `ANALYZE h;`, so `a-grouping-by-hops` (`gives up after: 1 groups`) and `past-a-first-column` (`gives up after: 1 values of g`) both give up onto a scan/map and never complete by hops or skip in `sqltests/`. Adding an analysed setup/test in `sqltests/` would exercise completion directly.
3. **Commented/advertised cases missing in `sqltests/`**:
   - `sqltests/writes/update.sqltest:42-43` mentions *"a swap of two names"* but only shifts `id` (never swaps two rows' unique keys).
   - `sqltests/subqueries/writes.sqltest:2` mentions subqueries in *"a sort key"*, yet has no `UPDATE`/`DELETE ... ORDER BY (SELECT ...) LIMIT ...` test.

### Key Feature Gaps Present in Rust Tests Only (Absent from `sqltests/`)
- **Expressions & Logic**: `NULL AND <error>` / `NULL OR <error>` in `SELECT` vs `WHERE`; `nullif(NULL, 1 / 0)`; `abs`/`round`/`floor`/`ceil` on `±inf`/`±NaN` and `round(-0.4) = -0.0`; `substr` `i64::MIN`/`i64::MAX` boundaries & combining accents; `LIKE` backtracking, `ESCAPE '%'`, letter escape under `nocase`; row-value evaluation order & `COLLATE`/left-subquery refusals; `HAVING sum(n)` on aggregate alias; `system.*` quoting/casing (`SYSTEM.Tables`, `"System".tables`); `INTEGER` vs `REAL` boundary comparisons.
- **Schema & Writes**: `UPDATE`/`DELETE`/`ORDER BY` after `ALTER TABLE`, `DROP INDEX` then `ALTER TABLE DROP`, `system.statistics` unchanged after `ALTER TABLE`, `ALTER TABLE` constraint order & fill boundary refusals; reverse-direction `BuildWithRows` (`CREATE INDEX` -> write); `ANALYZE system.nosuch` / `other.users` / `System.Tables`; multi-row write atomicity on last-row failure; 0-row row subquery in `UPDATE SET (a, b) = (SELECT ...)`; row-value predicates in `UPDATE`/`DELETE` `WHERE`; parameters in `SET (a, b) = (?, ?)`; concurrent `INSERT` + `INSERT`; large BLOBs / multi-byte UTF-8 in writes; Halloween `UPDATE ... ORDER BY ... LIMIT` through the modified index.
- **Single-Table Queries, Ordering, Grouping & `UNION`**: 3-column equivalence classes, `HAVING` pushdown with `BETWEEN`/`NOT IN`/`IS NOT NULL`/`<>`; `Access::Merged` with NULLs/`nocase`/`LIKE`/`UPDATE`/`DELETE`; `As::alone` on `REAL`/`BOOLEAN`/`BLOB`/`i64::MIN`/whole-index `ORDER BY`/`UPDATE`; filtered `min`/`max` fallback; partial-key index order (`Runs`) and carry-on fallback (`carried_on`); `groups_in_order` stopping before an error past `LIMIT` and falling back past budget; `SELECT DISTINCT` sort-key elimination, `-0.0`/`0.0`, `BLOB`, `BOOLEAN`, non-selected `ORDER BY`; `GROUP BY` with `NULL` keys, `-0.0` vs `0.0`, `nocase` first-row spelling; `sum` integer overflow, `avg` over overflowing `i64` sum, `REAL` special values in aggregates; `UNION` collation resolution/errors, type mismatch errors, `-0.0` vs `0.0`, 4-arm mixed chains, short-circuiting later-arm error under `LIMIT`.
- **Joins & Proofs**: Multi-column keyed holds; `Operand::Known` lookups (tiny script tables currently hold instead of looking up), `kept by:` lookups, `Access::Merged`/`Access::Skipped` inside a join step, partial-key ordered joins; `RIGHT JOIN` with `GROUP BY`/`HAVING`/`DISTINCT`/`ORDER BY ... LIMIT`, `RIGHT JOIN` converted to `INNER JOIN`, and `WHERE` lent to `RIGHT JOIN`'s `ON`; `Layout::crossed` in `explain/joins.sqltest`; `SELECT DISTINCT` proved away over a join; `EXPLAIN ESTIMATE` with outer joins, lookups, `(counted)`, and `ANALYZE`d joins.
- **Subqueries & `EXPLAIN`**: Correlated subqueries in `GROUP BY` and `ORDER BY`; correlated subquery caching; derived-table merge/carry edge cases (no-`GROUP BY` aggregate with non-bare item, `RIGHT JOIN`, correlated merge, error-guarding filter order); Stage 7 rule 14 lifted and Stage 8 `rule_keyed` (after `ANALYZE`); scalar aggregate subquery joins (`sum(REAL)`, `avg`, `min`, `count(DISTINCT)`, `sum(INTEGER)` unrewritten); `EXPLAIN` of `in order: the first K of M keys`, parameters, complex expressions, `INSERT ... VALUES` >8-row truncation, and `IF EXISTS`/`IF NOT EXISTS` -> `nothing`.

---

## Status

Tests written on 3 December 2026 for all of it but what is listed last. The report above is left as it was written. Where each part's tests are:

| Items | Tests |
|---|---|
| 1 to 10 | `sqltests/`: `logic/between-in`, `logic/null`, `logic/truth`, `compare/` (each file but `types`), `cast/cast`, `arithmetic/` (each file), `params/params`, `select/query`, `select/aggregates`; a collation of the handle's own in `src/sql/tests/like.rs`, one it lacks in `functions.rs` |
| 11, 12 | `functions.rs`, `conditions.rs`, `proofs.rs` |
| 13 to 17 | `sqltests/`: `schema/` (each file but `names`), `writes/keys`, `system/tables`, `transactions/schema-and-rows`, `transactions/analyze`, `transactions/writes`, `transactions/one-client`; `alter_table.rs`, `indexes.rs` |
| 18 | `tests/sql_shell.rs`, the binary run as a process |
| 19 to 23 | `sqltests/`: `writes/` (each file), `subqueries/writes`; `write_reads.rs` |
| 24 to 29 | `conditions.rs`, `read_forms.rs`, `in_order.rs`; `sqltests/`: `select/`, `index/reads`, `arithmetic/functions`, `explain/groups`, `explain/single`, `explain/union` |
| 30 to 39 | `join_reads.rs`, `join_order.rs`, `proofs.rs`, `in_order.rs`; `sqltests/`: `joins/`, `explain/joins` |
| 40 to 47 | `sqltests/`: `subqueries/`, `explain/estimates`, `explain/subjoins`, `explain/writes`; `kept.rs`, `read_forms.rs`, `join_reads.rs`, `statistics.rs` |
| Part 2 | `sqltests/`, in the files above; the stale chain, the hops and the skip have analysed setups that take their reads, pinned in `explain/` |

Where the report and the code differ, the tests hold what the code and the guide say:

- **Two `ANALYZE`s at once** (item 17): the one committed first stays, whichever saw the later rows.
- **A write of no rows before a build** (items 15 and 23) does not refuse the build; after a build, every write is refused.
- **`DROP TABLE` beside another change of its table** (item 17) is a serialization failure of the table, not of the catalog. The guide said the catalog, and is corrected.
- **`WHERE a <= 1 OR a IS NULL`** (item 21) is a read of two ranges joined, not an index read alone; each half is tested alone.
- **A `SELECT DISTINCT` that reads an index alone** (item 27) reads no NULL's row: a range that holds NULLs is the point `IS NULL`, which gives the value itself.
- **A `LIMIT` inside a kept lookup** (item 33) ends the join, and what it kept goes with it: no later row can find half a lookup's rows.
- **`MERGE_NODES` and `MERGE_HEIGHT`** (item 39) are 1,024 and 128.
- **A made read's template of mixed collations** (item 47) cannot be made, since a template takes only its column's own; bounds of two number types take the same path.

Not covered:

- **The `sql` shell at a terminal** (item 18): its prompt, and a failure that does not end the session. The tests run it from a pipe and from its command line.
- **In scripts, covered in Rust alone** (Part 2): a join read in the order of its first keys and a batched lookup, which need longer tables than a script's, a read past a first column of several values, whose table would be twice as long, and the answers kept of a correlated subquery, which a script cannot see.
