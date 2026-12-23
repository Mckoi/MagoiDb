---
paths:
  - "src/model.rs"
  - "src/model/**"
  - "docs/data-model-plan.md"
  - "docs/sql-stop-plan.md"
---

# Data models (`src/model.rs`, `docs/data-model-plan.md`)

A *data model* owns a partition type. It decides how the type's record keys are used, gives applications an API made for one kind of work, and supplies the function that merges commits. This file covers the library that all models share, and `named`, the reference model. The table model has a file of its own, `.claude/rules/tables.md`.

The rustdoc describes each call and each format. `docs/client/merge-functions.md`, section 4, tells the author of a model how to use the library and which rules a merge function must keep. This file keeps the decisions, the reasons behind those rules, and the traps.

## Terms

- The *base* of a commit is the commit that its transaction began from. The *head* is the partition's last commit. The *proposal* is the tree that the client asks to have added.
- A *merge function* runs for every commit, on the partition's *worker*, a thread that takes one commit at a time. *On the head* means that the base is the head, so nothing needs merging. *Off the head* means that other commits came first.
- The *tree transaction* is `engine::Tx`, which knows no model. A model's *handle* is its own `Tx`, which wraps one. The terms of that layer, such as *edit log*, *in doubt* and *stop flag*, are defined in `.claude/rules/engine.md`.
- An *explicit append* adds bytes with `append` or an `Appender`. A *compaction* writes a record again as full leaves, with the same bytes.
- A *write set* is a list of the records that a commit changed, each with a `Change`. A *record-level merge* merges those records one by one.
- To *graft* is to point the merged tree at blocks that another version already has, so that no leaf is copied.
- An *operation log* is a record that lists what a transaction did. In this file, *the log* is always this one and never the partition's commit log. A *log entry* is an *action*, which changes something, or an *assertion*, which only checks. To *replay* the log is to apply its entries to the head.
- A *violation* rejects the commit, because the merge would give the same answer every time. The client may start again from the new head. Its *detail* is bytes for the client, in the model's encoding.
- A *failure* means that evaluating the same commit again may succeed.
- `Stop` is the type that model code returns to end a merge. It holds a violation or a failure, and has nothing to do with the stop flag.
- *Metadata* is what a model stores beside the user's data, such as its write set and its log.
- The *stamp* is a metadata record with the index of the commit's base.
- *System keys* are the top 65,536 record keys, which a model may reserve for its metadata.
- A *name*, in `named`, is a string that stands for a record's key. The *catalog* is the set of all names, kept in one record.

## Where the design is

The plans are built. The Implementation notes of `data-model-plan.md` say where the code departs from it.

| Part | Plan in `docs/` |
| --- | --- |
| The layers, and what the library leaves to the author | `data-model-plan.md`, sections 4 and 17 |
| The merge side, and record-level merges | `data-model-plan.md`, sections 7 and 8 |
| Explicit appends and compactions, and how they merge | `append-plan.md`, sections 6 to 8 |
| The operation log, and which keys a commit must cover | `data-model-plan.md`, section 9 |
| Failures and violations | `data-model-plan.md`, section 10 |
| Retry | `data-model-plan.md`, section 11 |
| The reference model, and what two clients see | `data-model-plan.md`, section 14 |
| The stamp, and the other results of the review | `data-model-plan.md`, "After the review" |
| Reading the entries between the base and the head | `schema-change-plan.md`, section 9 |
| Stopping a call | `sql-stop-plan.md`, section 5 |

## Decided with the user

- **The layers are application, model, tree transaction, B-tree.** The client talks to the model, and the model to the tree transaction.
- **Nothing below a model runs a transaction again.** What to do with a rejected commit is the model's choice. `named` hands it to its client.
- **Nothing below a model checks a key.** System keys are a shared convention that a model may adopt.
- A merge that is more than record by record is written by the model. It replays the operation log on the head. An action that cannot be done there rejects the commit.
- Which assertions to log is up to the model's author. The library stores them and hands them to the merge.
- The crate has one reference model for keyed records, `named`. The library should not gather many types.
- **Only a failure of the block store is a failure. Every other error is a violation.**
- A merged log is never held whole in memory, and a log's length has no limit.
- A bare tree transaction on a `named` partition is refused, by means of the stamp.

## Layering

`model` names `engine`, `collections`, `partition::merge` and what is below them. The library itself uses `collections` in one place only, to turn its errors into a `Stop`. The rest of its uses are in the models. `engine` and `partition` never name `model` in code, though their rustdoc links to it.

Because of that, `LocalConfig::default()` cannot register the models. An application passes `model::registry()`. **A partition type that is not registered gets `HeadOnly`, without an error**, and then every commit off the head is rejected.

## Rules for merges

- **Return a violation for anything that would give the same answer every time.** A failure is sent again until `commit_timeout`, and the commit then ends in doubt although it can never be added. `Stop` makes this choice when an error is converted with `?`.
- An error of a model's own becomes a violation with no detail unless the model converts it to a detail itself.
- A detail over `MAX_DETAIL` would make the worker seem silent. `Stop::into_decision` therefore drops the whole detail. It does not cut it short, since a cut detail could decode as another.
- **Write each rule once, over `Snapshot` and `Edit`.** The client runs it on its transaction, and the merge runs it on the `Merge`. `named` does this with `create_in`, `delete_in` and `open_in`.
- `base`, `head` and `proposal` borrow the `Merge`. A merge reads from one, lets go of it, and then edits.
- **Check every record before changing any.** `check` reads only the three stored versions and never the merged tree, so an earlier replay cannot affect it.
- Only explicit appends to one record merge with each other. A compaction merges with appends that were committed while it ran. It does not work the other way round: an append that was open while a compaction was committed is a conflict.
- The merge trusts what a write set declares. For a compaction, it does not compare the bytes.
- `take_range` is safe only if `unchanged_range` is true for the range and the merge has not edited it. Otherwise it overwrites what another client committed.
- `Merge::between` is `None` if there were more entries than the server sends. A merge function that reads them must handle that.
- The metadata of a merged commit must describe that commit. A grafted append may have landed at another offset than its write set says. If `Landed::grafted` is true, write the write set again from `Landed::changes`. If not, take the proposal's.
- On the head, `named` replays nothing, because the client already checked its rules on the same tree. It checks only the stamp and the write set there.

### Which keys a commit must cover

Off the head, every key that a transaction edited must be one of these three:

1. the model's own metadata, which the merge writes;
2. a record that the replay of the log rebuilds;
3. a record that the write set declares.

**A key that is none of these is lost from the merged tree without an error.** The library cannot check this, so a model's tests must.

An action that relies on a record being empty or missing must declare that record's key itself. To remove a missing record is no edit, so the edit log does not show it.

## Rules for the operation log

- A model calls `Log::finish` in every commit that has something pending, also if nothing was logged. Otherwise the new commit would carry the log of the commit before.
- `replay` also clears the head's log if the proposal has none, for the same reason.
- `replay` stops reading the log before it applies a log entry, so that `apply` can edit the tree.
- A log that does not decode is a violation with no detail. The length limit of a log entry keeps a damaged length from asking for gigabytes.
- The replay holds the partition's only worker. A log too long to replay within `evaluate_timeout` can be committed only on the head.

## Rules for `named`

- **Make every commit through `named::begin`.** The tree of a bare tree transaction still holds the write set and the log of its base's commit. The merge would take them for this commit's, and publish half a transaction. The stamp shows that they are old, and the merge then refuses the commit, on the head too.
- A test that builds a proposal by hand writes the metadata with `named::write_metadata`. A test that commits a bare transaction on purpose writes the stamp itself.
- A name's key is the hash of the name (`key_of`). Stored data depends on it, so it must never change. A test pins some keys.
- `open` makes the commit rely on the name, and `lookup` does not.
- `delete_name` declares the record's key even if the record was empty. Otherwise another client's append to it would survive without a name.
- `create` is refused if the name's key already holds a record. The merge makes two exceptions, in which the record-level merge decides about the key instead. One is that this transaction deleted the name earlier. The other is that the write set declares the key and the head left the record alone.
- If a name call fails part way, the catalog may have an edit that the log does not show. `commit` then returns `Interrupted`.
- The log is replayed before the records are checked. A violation says what went wrong, so it is reported ahead of a record's conflict.
- **A known limit:** a client can write to `key_of(name)` directly while another creates the name. If the `create` commits first, both commits are accepted, and the name points at bytes written without it. In the other order the `create` is refused.

## Retry

`Backoff` and `worth_another_attempt` are the parts of a loop that commits again. They are for callers, because no model runs a caller's transaction again. A caller's loop must never run its transaction again while a commit is in doubt. It resumes the commit first.

The one loop inside a model is the lease of the table model, which makes only its own small commit again. It may do so even in doubt, since the worst result is a wasted run of row ids.

## Stopping a call

Another thread can stop a model's work with the stop flag of the tree transaction. The tree looks at the flag in every read and edit. The rest is up to the model:

- Call `check_stop` before the first edit of a write, so that a stop up to then changes nothing.
- Call it in long work that reads nothing.
- End the transaction if a write of several edits stops part way. A stopped read between two edits does not fail the commit, so half of the write could be committed.

`tables` does all of the above. `named` does not, because its calls are short.

## Tests

They are in `src/model/tests/`, and each file's first comment says what it covers. The tests of `tables` are in `src/model/tables/tests/`.

- `records.rs` and `log.rs` build the trees by hand, without a cluster. Put a case of the record-level merge or of the replay there.
- `names.rs` runs clients on a simulated cluster. It has the table of what two clients see, which the plan and the client guide show too.
- `names_model.rs` runs random clients against a model in memory. It also replays each commit's log on the catalog of the commit before, which must give the commit's own catalog.
- The commit loop that tests use is `test_support::transact`, or `transact_with` for other waits.
- With `DB_BREAK_APPEND_HEAD_CHECK` set, `check_one` skips one check of an append. It shows that the partition service's model test notices a broken merge.

## Where things are

- `model.rs`: system keys, the trait `Model`, and the registry of all models.
- `model/merge.rs`: `Merge`, `At`, the record-level merge, and `Stop`.
- `model/write_set.rs`: the encoding of a write set, and `changes`, which makes one from a transaction's edit log.
- `model/log.rs`: the operation log, its replay, and `read_log`.
- `model/retry.rs`: the parts of a commit loop.
- `model/named.rs`: the reference model. `model/tables.rs` and `model/tables/`: the table model.
