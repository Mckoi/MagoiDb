# Syncing directories: implementation plan

A block server syncs what is in its files, but never the directory that holds their names. POSIX lets a
power loss undo a file's creation or rename unless its directory was synced too. This plan syncs the
directory at each place where the server goes on to rely on a name.

```text
                 today                              with this plan
                 -----                              --------------
a new block      create, sync file, answer          create, sync file, SYNC DIR, answer
a seal, a copy   rename, delete open file, answer   rename, SYNC DIR, delete open file, answer
a start          read, delete what is left over     read, SYNC DIR, delete what is left over
```

**Status:** written on 21 December 2026 against `9c330d3` and built the same day, all four steps
([Implementation notes](#implementation-notes)). At step 4's gate you kept the sync in the handler, as built (22
December 2026), so nothing is open. You confirmed all eight [assumptions](#assumptions) as written. What it
leaves (section 8) is entered in `docs/remaining_work.md`, sections 4 and 5. It took up the entry "No directory
is synced after a file is created or renamed" of `docs/remaining_work.md`, section 4.

In short:

1. **The case that matters most is the seal.** The server renames the sealed file into place and at once deletes
   the open file, the only other copy it has. If the deletion survives a power loss and the rename does not, the
   next start deletes the `.build` file as a leftover, and this server's copy of the block is gone.
2. **It costs little.** On the laptop server a directory sync took 0.02 ms after a create and about 1.3 ms after a
   rename. A block of 32 MiB needs one of each on each server (section 5).
3. **It adds no message, file or setting**, and changes nothing on Windows, where there is no such call.
4. **The simulator learns to lose names**, so that the tests can see the rule broken on any machine (section 6).

Four things are easy to miss:

- **On the laptop server this is unlikely to have bitten.** As I understand ext4, it writes a directory's changes in
  order, and syncing any file writes out those before it. With every service on one ext4 disk, the lookup service's
  sync of its journal then makes the rename durable before the seal is recorded. We rely on that without asking for
  it. It does not hold with the servers on different disks or machines, and other file systems may differ.
- **A restart needs the sync too.** If the process dies between the rename and the sync, the next start finds both
  files and deletes the open one, with the rename still not durable (section 2).
- **A directory's own name is in its parent.** Syncing `block-0` does not keep `block-0` itself. The lookup
  service's journal, which records where every block is, has the same gap (section 4).
- **A failed directory sync cannot be tried again.** After a failed `fsync` a later one can succeed although the
  change was lost, the rule `FileSync` already follows. So it stops the server (section 3).

## 1. What a lost name costs today

| Change undone | What the next start finds | What is lost |
| --- | --- | --- |
| A new block's creation (`new_block`) | No file | Every allocation acknowledged in it, on this server |
| A seal's or copy's rename, its deletion of the open file kept | A `.build` or `.fetch` file, which is deleted | This server's copy of the block |
| The same rename and deletion, both undone | The open file, frozen | Nothing: the block is copied again, or sealed again if no live server holds it (`reseal`) |
| A replacement copy's rename, once the old holder was told to delete its own | The same as the second row | One copy of the block |
| A rename to `.corrupt`, or a deletion | The old file again | Nothing: it is found damaged, or dropped, again |
| The cut-off file, `existing_below` | No file | Nothing: the next registration gives a higher cut-off, so more blocks are taken as incomplete, never fewer |

- **With one copy, or every server on one machine**, "this server's copy" can be the only one.
- **A lost open block can come back looking whole.** The next client to use it sends `NewBlock`, and the server makes
  it again, empty and *complete*, because its id is above the cut-off. A seal can then decide on the empty list. The
  block services plan accepted this as rare (its Implementation notes, "The cut-off notices only a wiped directory").
  Syncing the creation closes the power-loss way into it.

## 2. Where the directory is synced

All in the block server's own directory, on its own thread:

1. **After a create**: `BlockServer::new_block` (`src/block_server.rs`) and the block a freeze makes
   (`freeze`, `src/block_server/seal.rs`), before the block is put in `blocks` and the answer is given.
2. **After the rename in `built` and in `checked`** (`src/block_server/seal.rs`), before `replace_with_sealed`,
   which deletes the open file, and before `Built` or `Fetched` is sent.
3. **At open** (`BlockServer::open`), once, after the directory is read and before the first deletion. Whatever the
   start found is then durable before it acts on it or registers it.

**Not synced**, by the last two rows of section 1's table: renames to `.corrupt`, deletions, and the cut-off file.
The temporary files need nothing either: their contents are synced under the temporary name before the rename, as
today, and only the final name is relied on.

**The order in `built`**, which is the heart of the fix:

```text
rename <block>.<job>.build -> <block>.sealed
sync the directory
delete <block>.open                             (replace_with_sealed)
send Built
```

If the power goes before the sync, the open file is still there. If it goes after, the sealed file is. If the
deletion is undone, both are there, and a start already keeps the sealed one and deletes the open one.

## 3. The call, and when it fails

`src/partition/log.rs` already has `sync_dir`, which opens the directory and syncs it on Unix and does nothing
elsewhere. It moves to a module of its own, `src/service/names.rs`, beside `FileSync`, and the partition log uses it
from there:

```rust
/// Renames `from` to `to`, a name in the same directory. Not durable until `sync_dir`.
pub(crate) fn rename(from: &Path, to: &Path) -> io::Result<()>;

/// Notes that `path` was created. Does nothing outside tests.
pub(crate) fn created(path: &Path);

/// Makes every name in `dir` durable, on Unix and with `sync` on.
pub(crate) fn sync_dir(dir: &Path, sync: bool) -> io::Result<()>;
```

- **It takes a directory**, not a file's path, so its callers in the log pass the parent.
- **With `sync_writes` off** the block server syncs no directory, as it syncs no file. The partition log goes on
  syncing its directory whatever its config says, as today.
- **A failure stops the server.** `BlockServer` gains `sync_names(&mut self) -> bool`, which sets `sync_failed` as a
  failed sync in a freeze does. The caller then returns at once: it deletes nothing and answers nothing, and the next
  `begin_sync` ends the service. A failure at open fails the open.
- **A new block whose directory sync fails is not answered `Rejected`**, though one whose file sync fails is. That
  file is deleted and nothing else depends on it. The directory holds every block's name.

## 4. The names above the block server's

The same gap exists wherever a system makes a directory or a file it then relies on. Losing one of these loses more
than a block, so they are fixed in the same piece of work (assumption 2):

| Name | Made by | Synced |
| --- | --- | --- |
| `block-N`, `partition-N`, `lookup` | Each service's `open` | The system's directory, by `Engine::local` once every service is open and before it returns |
| The system's directory | `Engine::local`, the reshape | The parent of each directory it had to make, when it makes it |
| The lookup service's journal | `Journal::open` | `lookup`, at every open |
| `magoi.shape` | `shape::write` | The system's directory, after the rename |
| A new partition's log | `Log::create`, `finish_creation` | `partition-N`, after the rename, as a move of entries does, and at every open |
| A reshape's copied blocks, cut-offs and journal | `reshape_dirs` | Each directory once its files are written, all before the shape file |

- **The reshape matters because an operator may delete the source** once it reports success.
- **A new log** has a safeguard: a start finishes a creation whose rename was undone (`finish_creation`). It rests on
  the temporary name having survived, so the sync is added and the safeguard stays.
- **The parent of a directory we did not make is never opened.** It may not be readable by the server's user, and a
  system that starts today must still start.

## 5. What it costs

Measured on 21 December 2026 on the laptop server (ext4, SATA disk, otherwise idle), three runs of 60 rounds in a
directory of 10 files and one of 2,000. Median, in ms, over five of the six sets:

| Operation | Time | New |
| --- | --- | --- |
| Create a file, write 16 bytes, sync it | 1.2 to 1.5 | |
| Sync the directory after it | 0.01 to 0.02 | yes |
| Rename | 0.02 to 0.06 | |
| Sync the directory after it | 1.0 to 1.3 (p95 up to 2.1) | yes |

- **The first set was far slower**: about 78 ms for each create and for each sync after a rename. The syncs already
  made today slowed as much as the new one. I did not find out why.
- **After a create it is nearly free** because the file's own sync has just written the name out too.
- **On the server's thread** a sync after a rename holds up other requests for as long as it lasts. That is once for
  each block sealed or copied. Beside writers a sync there takes some 5 to 7 ms at the median, so expect that rather
  than 1.3.
- **It is less than `NewBlock` already takes** in its handler, up to 141 ms under heavy writes
  (`docs/remaining_work.md`, section 4).

These numbers are of the system calls alone. Step 4 measures the services.

## 6. Tests

The simulator cuts a file back to its synced length when a service loses power, using the lengths `FileSync` reports
to `test_support::synced`. It knows nothing of names, so today no test can fail for the lack of a directory sync.

**A record of names not yet durable** goes beside it: `test_support::names`, filled by `names::rename` and
`names::created` and emptied for a directory by `sync_dir`, whether or not syncing is on, as `synced` is. On a power
loss, `SimNetwork::crash` first undoes what is in the record for the service's directory:

- a created file is removed;
- a renamed file gets its old name back, and a file the rename replaced is put back (the record keeps its bytes).

**Deletions stay done.** That is the worst order POSIX allows, and the one that loses data. A planned power loss
undoes every name, and a seeded one undoes each with even odds. The crash happens after a handler returns, so with
the fix nothing is ever in the record then, and the model tests' runs do not change.

**New tests:**

1. In `block_server/tests/`: after `new_block`, a freeze that makes a block, a build and a copy, the record is empty.
2. A directory sync made to fail (`failing_syncs`, by the directory's path) in each of those four: no answer, the
   open file still there, and the next `begin_sync` an error. At open, the open fails.
3. An open with both files of a block syncs the directory before it deletes the open one: made to fail, both files
   are still there.
4. In `cluster_tests/crashes.rs`: every server of a set loses power after the first write to a new block was
   acknowledged, and in another test after each has put its sealed file in place, and every acknowledged allocation is
   read back. Once with three copies and once in the single shape. The power has to go after the acknowledgement: a
   block lost before it holds nothing a client was promised.
5. For section 4: the record is empty after each service's open, `Log::create`, `shape::write` and a reshape.

**Deliberate breaks**, each to fail a named test and then be undone:

- `DB_SKIP_DIR_SYNC`, a switch like `DB_SKIP_SYNC_AT_OPEN`: `sync_dir` does nothing and leaves the record. The crash
  tests must fail, and the cluster model test is expected to.
- The sync moved after `replace_with_sealed` in `built`, and in `checked`: test 2.
- The sync at open moved after the deletions: test 3.
- A failure ignored, in each caller: test 2.

**What no test shows** is that the operating system's call does what it promises. The tests hold where it is called and
what follows. Only the Unix build compiles it, so step 4 also runs every test on the laptop server.

## 7. Build steps

1. **The module and the record.** `service/names.rs`, with the partition log moved onto it; `test_support::names`,
   the simulator's undoing and the switch. No service behaves differently. *Done when* every test passes and a unit
   test shows a create, a rename and a rename over a file each undone.
2. **The block server.** Section 2's three places and `sync_names`, with tests 1 to 4 and their breaks. *Done when*
   each break fails the test named for it.
3. **The names above it.** Section 4, with test 5.
4. **Measure, on the laptop server.** Every test there; then `load seals`, `load commits` and `load all`, before and
   after, interleaved, three rounds each with the disk probed around them (`docs/remaining_work.md`, section 6).
   **Gate:** the numbers are put to you. I expect no difference beyond the disk's own noise. If handlers are clearly
   slower, assumption 3's other choice is the remedy.

**Documents changed with it:** `.claude/rules/block-services.md`, and `engine.md` and `partition.md` for step 3;
`docs/remaining_work.md` (section 4's entry, and "Syncing directories" in section 5) and `AGENTS.md`. The client guide
and the operator's guide describe none of this.

## 8. What it leaves

- **Windows.** There is no equivalent call in the standard library, so names there rest on NTFS's own journal, as
  the partition log's do today.
- **One open file lost some other way**, such as by hand or by a damaged file system, still comes back as a complete
  empty block (section 1).
- **Making files off the server's thread** (`docs/sync-thread-plan.md`, section 17).
- **Fewer syncs**, by one directory sync for several names. One a block is already rare.

## Assumptions

**You confirmed all eight as written on 21 December 2026.** Each is given with its other choice.

1. **The directory is synced where a name is relied on**, and not after a deletion, a rename to `.corrupt` or the
   cut-off file. *Other choice:* after every change, which is simpler to state and adds syncs that protect nothing.
2. **Section 4 is part of this work.** Keeping a block's name is worth little if the name of its directory, or the
   journal that says where the block is, can still be lost. *Other choice:* the block servers' own files alone, as the
   request was worded: step 3 left out and entered in `docs/remaining_work.md`.
3. **The sync is made in the handler**, as a new file's is. *Other choice:* in the service's next sync job, with the
   deletion and the answer held until it ends. That never holds up the thread, but the server must keep blocks that
   are between the rename and the sync, and a crash there needs tests of its own.
4. **A failed directory sync stops the server**, for a new block too. *Other choice:* refuse the new block and go on,
   trusting a later sync of the same directory.
5. **No sync with `sync_writes` off.** *Other choice:* always, as the partition log does.
6. **One sync at every open, of a directory that may need none.** It covers a process that died before its sync, and
   files made before this plan. *Other choice:* only where a start finds both files of a block, which misses a new
   block's name.
7. **The simulator undoes creations and renames and keeps deletions.** *Other choice:* undo a run of the latest
   changes in order, as ext4 would. That is kinder, and would pass a server that deletes too early.
8. **Nothing is done on Windows.** *Other choice:* open the directory through a call of the platform's own, with a
   declaration of it in the library, for a system meant to run on Linux.

## Implementation notes

Built on 21 December 2026, all four steps, against `9c330d3`. No step made a commit.

### Steps

1. **The module and the record.** `src/service/names.rs` has `rename`, `created`, `sync_dir`, and three the plan
   does not name: `dir_of`, `create_dirs` and `create_dirs_synced`. `test_support::names` is the record,
   `SimNetwork::crash` undoes what is in it, and `DB_SKIP_DIR_SYNC` is the switch. The whole library suite passed
   after it.
2. **The block server.** `sync_names`, called in `new_block`, `freeze`, `built` and `checked`, and `sync_dir` in
   `open`. `new_block` returns an `Option`: `None` is no answer.
3. **The names above it**, by section 4's table.
4. **Measured on the laptop server** (below), every test passing there and on the development PC on the final code
   (1,630 and 1,631 library tests, one being for Windows alone), and `server/`'s on the PC. The gate is
   decided (below).

### Where the code departs from the plan, or fills it in

- **Once any sync in a handler has failed, `sync_names` returns false without trying.** The runner may hand the
  server more messages of the same batch before the next sync point, and a second sync of the directory could
  succeed although the first one's names were lost.
- **A new partition log whose directory sync fails is marked failed** (`FileSync::fail`), as a move marks it.
  `Log::create` returning an error would have had the server delete the file and make it again later, trying the
  sync again.
- **So is a log whose first move could not sync the directory for `<id>.old`.** That move was tried again
  after `retry_interval`, which the rule of section 3 forbids. It is older than this plan.
- **The partition server's `end_sync` fails on a failed log too**, where only `begin_sync` did. An answer produced
  while a sync is in flight can leave at that sync's end, before the next begins.
- **The partition server syncs its directory at open before it finishes or deletes anything**, and again after
  `finish_creation`'s rename.
- **A reshape syncs its target as soon as `lookup/` is made**, beside section 4's syncs. That name is what makes
  `Engine::local` refuse a target left part way. Without it, `Engine::local` would take the copied files for a new
  system.
- **The system's directory is synced whatever the config's three sync settings say**, as `magoi.shape` always is.
- **A directory's creation goes in the record too**, under its parent, so that a test can see `Engine::local` sync it.
- **A first start under a parent this user can write and not read now fails**, since the parent has to be opened to be
  synced. The next start finds the directory there and goes on. Section 4 accepts this only for a directory that was
  already there.

### Deliberate breaks

Each was made in a copy of the tree, and the module's and services' tests run. `DB_SKIP_DIR_SYNC` was run on its own.

| Break | Fails |
| --- | --- |
| `DB_SKIP_DIR_SYNC` | The four new crash tests, the four tests of `block_server/tests/names.rs`, both cluster model tests and eleven more |
| The sync after `replace_with_sealed`, in `built` and in `checked` | `a_directory_sync_that_fails_answers_nothing_deletes_nothing_and_stops_the_server` |
| The sync at open after the deletions, left out, or its failure ignored | `a_start_syncs_the_directory_before_it_deletes_anything` |
| A failure ignored in `new_block`, `freeze`, `built`, `checked` | `a_directory_sync_that_fails_answers_nothing_...` |
| `sync_names` tried again after a failure | the same |
| `sync_names` not stopping the server | the same, and `a_directory_sync_that_fails_during_a_sync_fails_its_end` |
| `Engine::local` not syncing the system's directory | `every_name_of_a_system_is_durable_once_it_starts` |
| `Engine::local` not syncing the parent of what it made | `a_new_systems_own_name_is_durable_or_it_does_not_start` |
| The parent synced though nothing was made | `directories_made_are_named_from_the_outermost_and_synced` |
| `Journal::open` not syncing, or only when it creates the file | `the_journals_name_is_durable_once_it_opens` |
| `shape::write` not syncing | `the_shape_files_name_is_durable_once_written` |
| `Log::create` not syncing, or its failure ignored | `a_logs_names_are_durable_once_made`, `a_new_log_whose_name_may_be_lost_stops_the_server` |
| `end_sync` passing a failed log | `a_new_log_whose_name_may_be_lost_stops_the_server` |
| The partition server not syncing first at open, or after `finish_creation` | `a_start_makes_the_names_of_its_logs_durable` |
| A failed directory sync in a log's first move tried again | `a_logs_names_are_durable_once_made` |
| The reshape not syncing the block servers' directories, or `lookup` | `a_reshape_whose_names_may_be_lost_fails_with_no_shape_file` |
| The reshape not syncing the target before the shape file, or as it takes it | `a_reshape_stopped_after_any_step_leaves_the_source_and_a_target_that_does_not_start` |

### Measured on the laptop server

Built from `9c330d3` ("before") and with the plan ("after"), syncing on, three copies, the runs interleaved and the
order swapped each round, by `~/db_work/dirsync-step4.sh`; results in `~/db_work/results/dirsync/`. Three rounds of
`seals`, `commits` and `all`, then two more of `commits` and `all`, because the disk's slow spells had fallen on two
runs of "after" and one of "before". "After" was built before one change, to what a log's first move does when its
directory's sync fails, for the first three rounds.

**What the server's thread spends**, over all rounds and servers, mean ms:

| Handler | Before | After | |
| --- | --- | --- | --- |
| `SealedBuilt`, which puts a built or copied file in place | 5.3 (230) | 8.7 (254) | slower in all 8 pairs of runs, by 2.0 to 5.0 |
| `NewBlock` | 1.2 (621) | 1.3 (672) | higher in 6 of 8 pairs, by about 0.1 |
| `Freeze` | 1.6 (228) | 1.5 (246) | the same |

**What clients see**, medians over the runs, each line's slow spells left in:

| | Before | After |
| --- | --- | --- |
| `seals`, writes a second (8 runs) | 257 | 302 |
| Commits a second, 1 client on 1 partition (10 runs) | 167 | 164 |
| 4 on 1 | 133 | 132 |
| 4 on 4 | 286 | 285 |

- **`seals` falls at about 250 or at about 300 in both**, so 302 against 257 is not a gain. In the three runs of
  `seals` alone both give 286 at the mean, with a p50 of 11.5 to 12.7 ms.
- **The slow spells hit both**: a line of 4 or 61 commits a second after, one of 53 before, and two of `all`'s read
  tests before.
- **`NewBlock`'s 0.1 ms is spread over calls that mostly make nothing** (the block is there already). For each block
  made it is nearer 0.5 ms, more than the 0.02 ms of section 5, but these counts cannot separate it cleanly.
- **The 3.4 ms is the rename's directory sync**, as section 5 foresaw (1.3 ms alone, 5 to 7 beside writers). A server
  sealed about one block every two seconds here, so it is about 0.2% of its thread's time.

**The gate: you kept the sync in the handler, as built, on 22 December 2026.** Section 7 says that if handlers are
clearly slower, assumption 3's other choice is the remedy. One is, by an amount no client's number shows. The other
choice needs a state for blocks between their rename and its sync, and crash tests of its own, to save 3.4 ms a block.
