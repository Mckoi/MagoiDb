---
paths:
  - "src/**"
  - "docs/client/**"
  - "examples/**"
---

# Client guide (`docs/client/`)

The guide for agents writing application code against the database, and for those writing a data model: `introduction.md`, `transactions.md`, `merge-functions.md`, `collections.md`, `tables.md` and `sql.md` (`CLAUDE.md`'s "Three kinds of work" says which to read for what). Unlike the plans, which are history once built, it describes how things are and is kept current.

It leaves out, on purpose, the block services, the tree's stored structure, replication and failover, except where one explains something a client sees (`InDoubt`, a head index that counts no-op entries, the block servers' read workers and the sync thread in "Settings for speed", which a client sets through `LocalConfig`, and the shapes as a config chooses them: `LocalConfig::single()`, `Shape` and the shape rule). Don't add them. How a system is backed up, promoted or demoted is in `docs/operations.md`, the operator's document, which is not part of the guide.

**Keeping it current.** A change to any of these updates the guide in the same piece of work:

| Change | Update |
| --- | --- |
| A public call of `magoi` added, removed or changed; `Error`; `Settings` and `LocalConfig` (`single()`, `shape()`, the shape rule and its refusals) | `introduction.md` section 4, and wherever the call is used in a snippet |
| A public call of `named`'s handle or view, `named::Error`, its keys or its limits (`MAX_NAME`, `key_of`) | `introduction.md` sections 4 and 5, `merge-functions.md` section 3 |
| Record semantics (missing records, holes, the size limit) | `introduction.md` section 5 |
| Something on the "what is not there" list gets built (cross-partition work, listing or deleting partitions, remote systems, async, read conflicts, reclaiming space, a `PendingCommit` that outlives the process) | `introduction.md` sections 6 and 8 |
| `named::Tx::commit`'s order, the primary's checks on a `Commit`, `CommitRejection`, what `PartitionClient` sends again, `Backoff`, `worth_another_attempt`, `resume` | `transactions.md` |
| The record-level rules (`Merge::check`, `apply`), the write set's format, the log's format, `replay` or `read_log`, `Stop`, `MergeFunction`, `Proposal` (its `between`), `Merge::between`, `Decision`, the `Registry`, `Model`, `register`, what the worker does with a verdict or a failure, the tree calls a model uses (`same_record_at`, `same_prefix_at`, `clone_record`, `clone_suffix`) | `merge-functions.md`, and `introduction.md` section 7 |
| A public call of `collections` added, removed or changed; a stored layout or encoding; `collections::Error`; what a call reads | `collections.md`, and wherever the call is used in a snippet |
| A public call of `sql` added, removed or changed; `sql::Error`, `NameError` or `ParameterError`; a statement run, or a part of one refused; a form of expression run or refused, or a rule of expressions (the types, NULL, comparison and collations, arithmetic, `CAST`, the order of evaluation, folding, parameters); a function added or changed, or `LIKE`'s rules; an aggregate, or a rule of aggregate queries (what makes one, the row a group shows, a group's equality, where an alias is found, `HAVING`, `DISTINCT`, what they read); a limit (`MAX_TEXT`, 16 MiB); the names and types of a result's columns; the rule of names; invented key names; a system table, or one of its columns; what a query reads through an index (the forms an index answers, a `LIKE`'s stem, the rule, the 64 ranges, `WALK_FACTOR` and the two reads); a rule of joins (the kinds, the flat reading, the joined row, names among the sources, an `ON`'s and a conjunct's place, the groups' NULLs, the order of the loops and what the planner chooses it by, the reads of a later table, the estimate's numbers `SEARCH`, `TRY`, `ROWS_A_VALUE`, `ROW_BYTES`, `UNCOUNTED_ROWS` and `EXACT_TABLES`, `HOLD_BYTES`) | `sql.md`, and `introduction.md` section 4 |
| A public call of `tables` added, removed or changed (`Collations`' `compare_text`, `with_stem_end` and `stem_end` among them); `tables::Error`, `Rejection` or `worth_another_attempt`; what the merge refuses; a limit (`MAX_ROW`, `INLINE_MAX`, `MAX_NAME`, `LEASE_IDS`, the 4,024 slots, `CATCH_UP_ROWS`, `CATCH_UP_ROWS_PLAIN`, `CATCH_UP_LOG_BYTES`) or the prefix rules; the rules of a change of schema (fill values, builds and rows, the schema count); new numbers from the load tool's `tables`, `tables-writers`, `catch-up-reads` or `index-build` | `tables.md`, and `introduction.md` section 7 for what the merge refuses |
| A default the guide quotes: three servers of each kind, `Backoff`'s 10 attempts and waits bounded from 2 ms to 250 ms, `commit_timeout` 60 s, `max_base_age` an hour, `max_queue` 64, `evaluate_timeout` 30 s, `max_between` 4,096, the 1,024-byte conflict detail, the 1,023-byte name, the 64 KiB log entry, 4 read workers | Search the six files for the old value |
| `LocalConfig::sync_thread` or its default (`RunSettings::sync_thread`); new numbers from the load tool's `read-data`, or from its `commits` with `--sync-thread` | `introduction.md` section 4, "Settings for speed" |

**Checking it.** Every snippet was compiled and run on a `Magoi::local` system with `model::registry()` in its config, and so was every row of the two-client table in `merge-functions.md` (the rows of `tables.md`'s two-client table are run by the tests in `src/model/tables/tests/`); the two `InDoubt` pieces were compiled only, and the guide says so. To check a changed snippet or a new claim, paste it as written into a throwaway `examples/<name>.rs` (the crate keeps no examples), run `cargo run --example <name> -- <a scratch directory>`, then delete the example and its data directory. A claim that was not run says so in the guide. A snippet that edits a `named` partition goes through `named::begin`: a bare `Partition::begin` passes on the head and teaches the hazard below.

Five behaviours the runs showed, which the guide states and the source's comments do not put this plainly (rerun on `named` on 20 November 2026):

- A compaction merges with appends committed while it ran, but not the other way: an append open while a compaction of its record is committed is a `Conflict` (the compaction stored the bytes again, so `same_prefix_at(base, head)` fails), and goes through when run again.
- An append to a record missing in its base merges after a `put` that created the record meanwhile: `from` is 0, and a prefix of no bytes is always the same.
- A transaction cannot guard a record's absence. A `put` of the bytes it read makes another commit's change a conflict, but removing a missing record notes nothing.
- An append through `named::Tx::lookup` relies on nothing: after another client deleted the name of an empty record, it merges and leaves a record with no name, whose name `create` refuses until a transaction removes the record by key and then creates the name. Through `open`, it is refused.
- A bare `magoi::Tx` on a `named` partition writes no metadata of its own, and its tree carries the base entry's write set and log, which the merge would take as its own (half a transaction published, found by the review). The handle stamps each commit with its base's index (`named::STAMP`), and the merge refuses a proposal without its base's stamp, on the head and off it, as a `Conflict` with no detail. Tests and the load tool that build proposals by hand write the metadata with `named::write_metadata`. With `LocalConfig::default()` (no registry) a commit off the head is `Stale`.
