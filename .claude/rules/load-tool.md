---
paths:
  - "src/bin/load/**"
---

# Load tool (`src/bin/load/`)

The load tool of `docs/service-throughput-plan.md`, section 3, the binary `load`. `main.rs` holds the entry point and the usage line, `options.rs` the command line, `cluster.rs` the cluster it starts, `clients.rs` the timed clients and their seeded generator, `scenarios.rs` one function for each scenario, and `report.rs` the summaries and counter tables. It runs a lookup service, three block servers and, for commits, three partition servers (with `db::model::registry()`, and the `commits` scenario's partitions of type `named`, each commit's write set and stamp written by hand with `named::write_metadata`) on `LocalNetwork` threads, in directories on disk, with syncing on, and reports what the clients saw (rates, p50, p99, slowest) and each runner's counters. Scenarios: `writes`, `reads`, `seals`, `commits`, `flushes` (a B-tree flushed with 4 MiB windows and one block at a time), and `write-data DIR` / `read-data DIR` for reads that miss the page cache in a later run. Options include `--clients`, `--size`, `--batch` (allocations per `write_many`), `--seconds`, `--mib`, `--dir`, `--scrub-rate`, `--read-workers` and `--no-sync`. The numbers that decide later steps are taken on the second machine (an older laptop), and are recorded in the plans' Implementation notes.
