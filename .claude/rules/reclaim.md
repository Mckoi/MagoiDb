---
paths:
  - "src/reclaim.rs"
  - "src/reclaim/**"
  - "src/btree/links.rs"
  - "src/lookup/line.rs"
  - "src/lookup/retention.rs"
  - "src/lookup/rewrite.rs"
  - "src/block_server/rewrite.rs"
  - "src/wire/sweep.rs"
  - "src/wire/retention.rs"
  - "src/engine/sweeper.rs"
  - "docs/reclaim-space-plan.md"
---

# The sweeper (`src/reclaim.rs`)

The *sweeper* finds which stored blocks are still in use. With `ReclaimConfig::clear`, which is on by default, it has the space of the rest given back. It also drops old versions, where a partition's *retention* sets a time for them, but for those that it keeps as *snapshots*. It stands between `engine` and `partition`: it is a client of the lookup service, the block servers and the partitions' primaries, and none of them know of it. The module's comment defines *link*, *line* and *dead*. The design is `docs/reclaim-space-plan.md`.

- `reclaim.rs`: `ReclaimConfig` and the `Display` of a `Space`. `Engine::local` starts a sweeper unless `ReclaimConfig::enabled` is off.
- `btree/links.rs`: `BTree::links_at(old, new, note)` gives every block that `new` uses and `old` does not. It may give a block that `old` uses elsewhere in the tree. It never leaves one out. Its tests check that rule for every pair of many random versions.
- `lookup/line.rs`: the lookup service's part. It starts the seal of every block older than `LookupConfig::max_open_age`, by the time journaled when the block was created. It picks each group's line every `line_every` and sends it to the primaries (`MoveLine`) until each has it in a committed entry. A primary answers each time with what its log holds by then (`LineMoved`), not only once it holds what was asked for. Lines may be picked faster than they are asked for again, and the answer would then never come. A block counts as closed from the first answer to its freeze (`Record::BlockClosed`), not from the start of its seal, because it takes writes in between. A line that passes no further block of the group is not picked, since it would add an entry to every log and say nothing new.
- The line is what makes it safe to delete an unused block below it. A primary refuses a commit that wrote to a block below the line in its log (`CommitRejection::Expired`). So every entry that uses such a block comes before the line's entry, and the markers have looked at it. The checks are in `.claude/rules/partition.md`, and those of an upload in `.claude/rules/engine.md`.
- `lookup/rewrite.rs` and `block_server/rewrite.rs`: how the block services rewrite a block with less in it, or delete it, when the collector asks with `Message::Rewrite`. `.claude/rules/block-services.md` has the rules.
- `reclaim/marker.rs`: a marker serves some of the partitions. It reads their entries in batches (`GetEntries`), walks each version against the one before it, and writes the links to files in `reclaim/partition-<id>/`. It works at most about 2 s on one partition before it answers. One large version takes longer. A file that is damaged or missing makes it start that partition again from the oldest version kept.
- `reclaim/marker/files.rs`: the files of one partition. The *base* has all that the version at the cut uses. Each *period* after it has the links of the versions between two lines. The periods of one day are joined a week after it, so that years of history are some hundred files. A new file is always whole under its name before the ones it replaces are removed, and `Partition::open` removes what a crash left of those. Each snapshot has a file of what it uses and the next newer kept version does not. A scan opens each file when its ids come up and closes it at its end.
- `reclaim/collector.rs`: one collector leads the markers for all groups. It notes in `reclaim/group-<number>` when each piece of work was last done, so that a system which only ever runs for minutes gets all of it done. It adds up a group only once every partition of the group holds the group's line, and it lists the partitions after it has read the line. Both matter: a partition made before the line and not looked at could use a block that would count as dead.
- `reclaim/collector/clear.rs`: the *clearing pass*, after each look at a group. It takes the sealed blocks below the line that have been added up, and asks the markers for the ids used in each one just before it sends them. Rules that must hold:
  - The ids come from every partition of the group. Each marker's answer names the line it has looked up to. If that is below the group's line, the marker has lost its files and is starting again, so the group waits.
  - A block's sums are lowered once the lookup service says that the rewrite is done. If that answer is lost, the next pass asks for the block again, which does no harm.
  - An answer can arrive while the collector waits for another service. `receive` puts it in `ended`, and nothing else may drop it.
  - `RewriteEnd::Missing` says that a version uses something its block has not got. It stops the group, as a failed check does.
  - A pass takes `look_every` at the most, and the next one follows at once if blocks are left. Blocks that were refused go last.
  - A look made for `space_now` clears nothing.
- `reclaim/collector/expire.rs`: the *daily pass*, which moves the cuts up. The comment at its top has the steps. Rules that must hold:
  - **A marker goes by the cut that it reads in a committed entry**, never by one that it or the collector worked out. A version is dropped from the records only once no primary gives it any more.
  - The lookup service takes a cut only if it was worked out from the retention that the partition has at that moment (`lookup/retention.rs`). A window that is taken back therefore holds from that moment on.
  - A cut falls at the end of a period, on the entry that made the version. So `view_at` of the cut works, and the periods after it stay as they are. A clean-up can be about an hour late for that.
  - `at_least` counts the entries that changed the root. Lines and new primaries add entries without end, so counting all of them would leave a quiet partition with nothing to go back to.
  - After a cut has moved, the sums of blocks that the dropped versions may have used are wrong. They are counted again, and the newest version is checked, before anything is cleared.
  - What a marker says of how far its last step reached (`Collector::dropped`) counts only if the collector has seen every step since the last count. Otherwise all blocks are counted again.
  - Another sweeper may have moved the cut. `RewriteEnd::Missing` is then no fault while some partition's cut is above its base.
  - Nothing is dropped with `clear` off, or in a look made for `space_now`.
- `reclaim/marker/snapshots.rs`: which versions become snapshots, and what they use. Rules that must hold:
  - **The list of snapshots is the lookup service's.** The marker proposes, and the list says what is kept. A version is added only if it lies between the last cut and the new one, so its blocks are all still there. A sweeper that is behind can therefore not bring back a snapshot that another has dropped.
  - **A marker says what is used only once it has compared its files with that list** (`Partition::settled`). It does so at each start, each new cut and each start from nothing. Otherwise the blocks of a snapshot that its files lack would be cleared.
  - The files form a chain that goes back from the base. A new base therefore needs a new file for the newest snapshot, which is written before the base. Snapshots go from the oldest end only, so no other file changes then. A snapshot out of the middle could not be dropped without a walk.
  - A snapshot is the first entry with its root, found from the newest moment backwards. The search stops at the last cut, before which everything has been decided on.
  - A dropped snapshot makes the sums wrong as a new cut does, also where the cut has not moved. The group's file has the oldest snapshot that was counted.
  - Another sweeper may have dropped a snapshot. `RewriteEnd::Missing` is then no fault while a marker still has an older snapshot than the list.
  - **A new cut, and the snapshots to drop, are worked out from the lookup service's cut**, or from the marker's base if that is further on (`Marker::oldest_kept`). The base stays behind when the sweeper stops between moving a cut and taking it up, or when another sweeper moves it. A marker that went by its base would then drop snapshots that are to be kept.
  - The daily check walks the newest version alone, and no snapshot.
- The *check*: once a day the collector has the newest version of each partition walked whole, and compared with the links. A block that is missing there means a fault in the marker. The group is then stopped, with the reason in its file and in `Space`, and stays stopped after a restart.
- The *restart* of a stopped group (`Sweep::Restart`, `Engine::restart_group`, `admin space DIR --restart GROUP`): the markers forget the group's partitions, and the group's file is then written with nothing known. That order matters. If the system ends in between, the group is still stopped. The links are found anew from every version. No check counts as made, so the newest versions are checked before anything is cleared. A group that is not stopped is refused.
- `reclaim/links.rs`: a file of links, sorted by id, in pages with a checksum each. A piece belongs to the period that its `first` names. Its `through` does not tell, because a piece may be written part way through a version.
- `reclaim/threads.rs`: `Sweeper`, the threads on a `LocalNetwork`. `LocalConnector` owns it, so that it stops before the services do. The load tool starts one with `--sweep`.
- `wire/sweep.rs`: the messages between the parts, all inside `Message::Sweep`. A marker remembers its last answer, and gives it again to a request that is sent again.
- Tests (`reclaim/tests/`): `report.rs` compares the report, to the byte, with a full walk of every version, for two groups on a `SimCluster`, with restarts, with lost files and with faults. `support.rs` has `Sweeper` for a `SimCluster` and the `Oracle`. `local.rs` runs on `Engine::local`. `retention.rs` drops versions beside random work, with faults and over a simulated year: every version from the cut on is read whole, and every one before it has to be `Reclaimed`. `snapshots.rs` does the same with snapshots, and checks them against the log: each moment has its version. `short_runs.rs` has a system that runs for two minutes a day at the default intervals. Every interval must count the time that the system was stopped, or such a system would never give space back. `work.rs` has the random work. `marker/files/tests.rs` leaves the files as a crash could at each step. `collector.rs` runs the collector alone, against a lookup service and a marker that the test plays. `clear.rs` clears on a `SimCluster`: it reads every version whole soon after its commit, and again after each round through a client with an empty cache. That comparison does not rest on `links_at`, which the oracle and the markers share.

Every size counts one copy of the data. An allocation counts with the 12 bytes that a sealed file adds to it, so that the bytes used and the bytes stored in a block can be compared.
