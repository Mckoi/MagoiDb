---
paths:
  - "src/reclaim.rs"
  - "src/reclaim/**"
  - "src/btree/links.rs"
  - "src/lookup/line.rs"
  - "src/wire/sweep.rs"
  - "docs/reclaim-space-plan.md"
---

# The sweeper (`src/reclaim.rs`)

The *sweeper* finds which stored blocks are still in use. So far it only reports what it finds, and nothing is deleted. It stands between `engine` and `partition`: it is a client of the lookup service, the block servers and the partitions' primaries, and none of them know of it. The module's comment defines *link*, *line* and *dead*. The design is `docs/reclaim-space-plan.md`.

- `reclaim.rs`: `ReclaimConfig` and the `Display` of a `Space`. `Engine::local` starts a sweeper unless `ReclaimConfig::enabled` is off.
- `btree/links.rs`: `BTree::links_at(old, new, note)` gives every block that `new` uses and `old` does not. It may give a block that `old` uses elsewhere in the tree. It never leaves one out. Its tests check that rule for every pair of many random versions.
- `lookup/line.rs`: the lookup service's part. It starts the seal of every block older than `LookupConfig::max_open_age`, by the time journaled when the block was created. It picks each group's line every `line_every` and sends it to the primaries (`MoveLine`) until each has it in a committed entry (`LineMoved`). A block counts as closed from the first answer to its freeze (`Record::BlockClosed`), not from the start of its seal, because it takes writes in between. A line that passes no further block of the group is not picked, since it would add an entry to every log and say nothing new.
- `reclaim/marker.rs`: a marker serves some of the partitions. It reads their entries in batches (`GetEntries`), walks each version against the one before it, and writes the links to files in `reclaim/partition-<id>/`. It works at most about 2 s on one partition before it answers. One large version takes longer. A file that is damaged or missing makes it start that partition again from its first version.
- `reclaim/collector.rs`: one collector leads the markers for all groups. It notes in `reclaim/group-<number>` when each piece of work was last done, so that a system which only ever runs for minutes gets all of it done. It adds up a group only once every partition of the group holds the group's line, and it lists the partitions after it has read the line. Both matter: a partition made before the line and not looked at could use a block that would count as dead.
- The *check*: once a day the collector has the newest version of each partition walked whole, and compared with the links. A block that is missing there means a fault in the marker. The group is then stopped, with the reason in its file and in `Space`, and stays stopped after a restart. Removing the group's file and the partitions' directories starts it again.
- `reclaim/links.rs`: a file of links, sorted by id, in pages with a checksum each. A piece belongs to the period that its `first` names. Its `through` does not tell, because a piece may be written part way through a version.
- `reclaim/threads.rs`: `Sweeper`, the threads on a `LocalNetwork`. `LocalConnector` owns it, so that it stops before the services do. The load tool starts one with `--sweep`.
- `wire/sweep.rs`: the messages between the parts, all inside `Message::Sweep`. A marker remembers its last answer, and gives it again to a request that is sent again.
- Tests (`reclaim/tests/`): `report.rs` compares the report, to the byte, with a full walk of every version, for two groups on a `SimCluster`, with restarts, with lost files and with faults. `support.rs` has `Sweeper` for a `SimCluster` and the `Oracle`. `local.rs` runs on `Engine::local`.

Every size counts one copy of the data. An allocation counts with the 12 bytes that a sealed file adds to it, so that the bytes used and the bytes stored in a block can be compared.
