---
paths:
  - "src/engine.rs"
  - "src/engine/**"
  - "docs/client-api-plan.md"
  - "docs/single-server-plan.md"
  - "docs/operators/operations.md"
  - "src/bin/admin.rs"
  - "docs/sql-stop-plan.md"
  - "docs/sql-server-plan.md"
---

# Client API (`src/engine.rs`, `docs/client-api-plan.md`)

`Engine` is the handle that a program opens to a database system. From it come partitions, transactions and views. This layer also starts a whole system in one process, records the system's shape, and changes the shape of a stopped system.

Applications do not use its transactions directly. They use a data model of `src/model/` (`.claude/rules/model.md`), which is built on them.

The rustdoc describes each call, and the first comment of each file says what the file is for. `docs/operators/operations.md` describes shapes, files and the reshape for the operator. This file keeps the decisions, the rules that several files share, and the traps.

## Terms

- A partition's *log* has one *entry* for each commit. The *head* is the last committed entry. A transaction's *base* is the head that it began from.
- A *transaction* (`Tx`) is a tree opened at the head, edited in memory, and committed as one entry. The plans call it the *tree transaction*, to tell it from a model's own `Tx`. A *view* is a read-only tree at one entry.
- A *merge function* runs in the partition service. It decides whether a commit is added, and can apply it to a newer head than its base.
- A *failed edit* is an edit of a transaction, or of a record handle, that returned an error.
- The *edit log* lists the keys that a transaction edited, each with its `EditKind`. It is kept in memory only, for the model to read.
- An *explicit append* is one made with `append` or an `Appender`. A model may merge it with other clients' appends.
- A commit is *in doubt* if no answer came. It may or may not be in the log.
- A *client set* is a partition client and a block client, each with an address of its own. The *pool* keeps the idle ones.
- A *stop flag* is one that another thread sets to end a transaction's or a view's work early.
- A *group* is a set of partitions that share block files. Its *line* is a block id: no work that can still commit has written to a block below it.
- The *sweeper* is a background thread that finds which stored data no version uses.
- An *upload* stores bytes with no transaction open. A transaction *adopts* it by pointing a record at the stored blocks.
- A *shape* is four numbers: block servers, partition servers, copies of each block and members of each partition. It is *whole* if every server of a kind holds everything of that kind. The *single* shape has one of each.
- A *reshape* makes a new system, the *target*, from a stopped one, the *source*. The target usually has another shape. With the same shape, the reshape is a checked copy.

## Where the design is

These plans are built. Each plan's Implementation notes say where the code departs from it.

| Part | Plan in `docs/` |
| --- | --- |
| `Engine`, the pool, transactions, handles and views | `client-api-plan.md` |
| Why this layer knows no model, the edit log, `Snapshot` and `Edit` | `data-model-plan.md` |
| Explicit appends and compaction | `append-plan.md` |
| `record_from` and `next_record` | `chunked-rows-plan.md`, section 2 |
| Shapes, the shape file, `LocalConfig::single` and the reshape | `single-server-plan.md` |
| Stopping a transaction or a view | `sql-stop-plan.md`, section 5 |
| Uploads | `sql-server-plan.md`, section 7 |
| The names of files after a power loss | `directory-sync-plan.md` |
| The old entries of a log, which a reshape copies too | `commit-log-plan.md` |
| Groups, the sweeper, `Engine::space` and `version_at` | `reclaim-space-plan.md` |

## Decided with the user

- **This layer runs nothing again and knows no key rule.** It returns a rejection to its caller. A model checks its own keys, and records in the transaction what its merge function needs to know. If a model wants to run rejected work again, it has a loop of its own.
- Every call blocks.
- **A failed edit fails the commit.** `commit` returns the first such error and sends nothing, because a failed edit may have changed part of the tree. An edit that was refused and changed nothing counts too. A failed read or a refused seek does not.
- `commit` uses up the transaction. After a rejection or a failed flush, the changes are lost.
- **A commit in doubt is resumed and never made again.** Making it again could apply the changes twice.
- Each transaction, view and upload takes a whole client set, so no lock is held while a call blocks.
- After a commit in doubt, or a resume that ends in doubt again, only the set's partition client is replaced. It gets a new address, so that no late reply reaches a later request.
- `Write` on a `RecordMut` overwrites and extends the record, as for a file. To insert is a method of its own. Only one writable handle can be open at a time.
- `Engine::local` is the only public way in. It locks its directory, and waits until every server has registered.
- **Only a reshape changes a system's shape.** It works on a stopped system, writes a new directory, and goes between whole shapes only.
- The single shape has the same services as the others, the lookup service among them. Its heartbeat timeout is out of reach, because no other server could take over.
- The operator's tool is a binary of its own, `admin`, and its document is outside the client guide.

## Rules for transactions and handles

- **Every edit must keep its error for the commit.** In `Tx`, run it through `guarded`. In a record handle, run it through `edit_as`. An error found before either is reached must be given to `Tx::failed`.
- **Note the key in the edit log before the edit runs.** An edit that is applied in pieces can fail part way and leave some of them. Compaction is the exception: only its result says whether it changed anything, so its key is noted afterwards, also when it failed.
- An edit that changes nothing must note nothing. A note of an ordinary change would stop a model from merging the appends to the same record.
- Two kinds of edit on one key make it `Changed`. A write or an insert at a record's end is `Changed` too, because only an explicit append may be merged.
- A record handle that is dropped applies the bytes it still holds. If that fails, no caller sees the error, and only the failed commit shows it. The same goes for a `BufWriter` over an `Appender`.
- A model's `commit` may return another error first. That of `named` returns its own `Interrupted` first, and writing its metadata can also fail.
- After a failed edit, a handle reads the record's length again, because some pieces may have stayed.
- `commit` takes the stop flag out before its flush, so a commit is never stopped. A stopped edit is a failed edit. A stopped read is not, so a model must end its transaction itself where that matters.
- A transaction with no changes sends nothing, and returns its base.
- A client set must go back to the pool however a call ends. `Lease` does that when it is dropped. A transaction, view or upload moves the block client into its tree, and must put it back when it ends.

### Groups

A set serves partitions of several groups in turn. `Tx::begin` and `Upload::begin` therefore tell the block client the partition's group (`begin_work`), and `commit` sends what the client reports with `written`. An upload's blocks were written by earlier work, so `Tx::adopt` tells the client to count them too (`take_over`). `.claude/rules/block-services.md` says why groups must be kept apart.

An `Uploaded` holds no resource, and nothing marks its blocks as used. They are protected for `ReclaimConfig::unfinished_for`. After that they may be deleted, and three checks keep a commit from using them:

- `Tx::begin` notes the partition's line, which comes with the head. `Tx::adopt` refuses an upload from below it with `Error::UploadExpired`. That is an error of its own because a commit loop must not run it again.
- `Tx::check_upload` asks the same without editing. A model that edits before it adopts must call it before its first edit, as `tables` does.
- An upload that passes and expires later makes the commit `Expired`.

### Versions that are dropped

- A read that finds a block missing could mean a fault, or that the version has been dropped. `View::open` and `Tx::begin` give the block client a question to ask then (`ask_if_missing`): whether the version is before the partition's cut and is no snapshot (`Partition::is_reclaimed`). If so the error is `PartitionError::Reclaimed`, and otherwise the block store's `NotFound`.
- For a transaction the answer is also yes if the oldest block that it wrote to is below the line, because it may be reading back a change of its own that is gone.
- `Engine::give_back` removes the question from the client before another transaction gets it.

### `Snapshot` and `Edit`

`Snapshot` is what records can be read from, and `Edit` what they can be edited through. Code written over them, such as the collections, runs on a transaction, on a view and in a merge function. Not every type has both: a view cannot be edited, and the transaction of `tables` implements `Snapshot` only.

- `Record` and `Keys` name the block store in their type, not the connector. That is why they can read any tree, the trees of a merge function included.
- An implementation should give its own `record_from`, which can do in one walk of the tree what the provided one does in several.
- A model that hides its reserved keys ends the range of `keys` early, and ends each handle with `Record::ending_at`. Otherwise `next_record` would go on to a reserved key. Only the models of this crate can call `ending_at`.
- `Error::Model` carries a model's own error. This layer never makes one and never looks inside.

## Rules for a system in one process

- **Addresses are fixed**, because the lookup service's journal and the partitions' logs keep them. `engine/local.rs` lists them.
- `LocalConfig::default()` has an empty registry, so it knows no partition type. A program passes `model::registry()`.
- The shape is checked, or recorded in a new directory, before the lookup service opens. That service makes the directory `lookup/`, and `lookup/` without a shape file marks a target that was not finished.
- At every start, `Engine::local` makes the names in its directory durable, whatever the settings say about syncing. The last start may have died before it did so. It also syncs the parent of each directory that it had to make for the system.
- The sweeper starts after the services and stops before them (`.claude/rules/reclaim.md`). `LocalConfig::reclaim` holds its settings, and `Engine::local` copies four of them to the lookup service. With `enabled` off there is no sweeper, and no group's line moves. `engine/sweeper.rs` has what asks it, `Engine::space` and `change_retention` among them. A connector says where it is (`Connector::sweeper`).
- `Engine::local` accepts a shape that is not whole. Such a system cannot be reshaped.

## Rules for the reshape

- **The source is never changed.** It is locked and only read.
- **The shape file is written last**, once the target has been read back and every name in it is durable. A target that was not finished is then refused, by `Engine::local` and by another reshape.
- The target's `lookup/` is made durable before anything else is written. Without that name, `Engine::local` would take the rest for a new system.
- Refuse as much as possible before anything is written. Examples are a running source, a target that is not empty, and a journal that does not fit the source's shape.
- A block's sealed file is copied only if it passes its check, and the version in the journal goes first. If no server has that one, the target gets the union of the block's open files, as a seal does. If that is incomplete or there is none, it gets the longest sound sealed file of another version, and the target's journal names that version. This happens to a system stopped during a rewrite (`.claude/rules/block-services.md`).
- A block that was freed is not copied, and a file of it that a server still has is left behind.
- Of a partition, the target gets the most advanced log, and at least a majority of the members must have a sound one. A member whose old entries are missing or damaged counts as having none.
- An open block without a file on any server is not an error, because the lookup service creates blocks before a client writes to them. A partition that never had a primary may also have few logs or none.
- When you add a file to a server's directory, teach the reshape about it, since it copies only the files that it knows. The same goes for a journal record that names servers, because the target's servers are not the source's.

## Tests

They are in `src/engine/tests/`, and each file's first comment says what it covers. Most run on a simulated cluster, with the client on the test's thread. `local.rs`, `shapes.rs` and part of `reshape.rs` run a system on real threads.

- Most partitions are of type `PLAIN`, which takes only commits built on the head. Tests of merges, of commits in doubt and of the waits between attempts are in `src/model/tests/`. The commit loop that tests use is `test_support::transact`.
- The setup is in `test_support.rs` (`client_cluster`, `client_partition` and the like), because the tests of the layers above use it. `tests/support.rs` gives it shorter names.
- `support::quick` turns syncing off and makes timeouts short. A test that syncs uses `synced`, because one sync on a busy disk can outlast the short timeouts.
- A new kind of edit needs a case in `every_failed_edit_fails_the_commit`, in the tests of the edit log in `edits.rs`, and in `stop.rs`.
- The reshape can be stopped after each `Step`. `Layout` says where each server's files are, so that the tests can also reshape the files of a simulated cluster.

## Where things are

- `engine.rs`: `Engine`, `Partition`, `Settings`, and the traits `Connector`, `Snapshot` and `Edit`.
- In `engine/`: `tx.rs` has transactions, `view.rs` views and the key iterator, `record.rs` the record handles, and `upload.rs` uploads.
- `engine/pool.rs`: client sets and the pool. `engine/error.rs`: the error type.
- `engine/local.rs`: a system in one process. `engine/shape.rs`: shapes and the shape file. `engine/reshape.rs`: the reshape.
- `src/bin/admin.rs`: the operator's tool. A change to what it prints, to a shape rule or to the reshape also changes `docs/operators/operations.md`.
