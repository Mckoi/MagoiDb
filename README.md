# MagoiDB

An experimental, general-purpose data storage system designed by a human and written from scratch in Rust by AI. It is built on an immutable block store, copy-on-write record B\*-trees, replicated partition commit logs, and pluggable data models.

MagoiDB separates storage from semantics: partitions store variable-length byte records whose concurrency rules are defined by pluggable *data models*. The library ships with a keyed/named record model (`named`), single-record data structures (`collections`), and a relational table model (`tables`) with an embedded SQL engine (`magoidb::sql`) built on top of it.

**Distributed by design, single-process today.** Lookup, block, and partition services are architected as independent, non-blocking message-passing nodes with replication and Raft-style primary election, ready to run across machines once a network transport is plugged in. In the current implementation, all services run in a single process over an in-process transport.

The core crate (`magoidb`) and SQL parser (`sqlparse`) have **zero external dependencies**. An optional TCP SQL server and client bindings live as standalone extras alongside the core workspace.

> **Warning — Experimental (use at your own risk):** This project is built for exploration and learning, not production use. Storage formats and wire protocols change in place with no backward compatibility, and all services currently run in a single process on one disk.

---

## Features

### Immutable Storage & Copy-on-Write Record B\*-Tree (`magoidb::engine`, `magoidb::btree`, `magoidb::block_store`)
- **No in-place mutation**: Every write produces new immutable blocks and a new copy-on-write B\*-tree root. Historical versions stay readable (`view_at`) without locks and without blocking writers for as long as they are retained (indefinitely by default).
- **Space reclamation and retention**: A background sweeper reclaims space from unused blocks (aborted commits, orphaned uploads, and dropped versions). Each partition can also be configured with a retention window and optional periodic snapshots (for example, one per day) via `admin retention`.
- **File-like sparse byte records**: 128-bit `RecordKey`s address variable-length byte sequences supporting random reads, inserts, overwrites, deletes, explicit appends, sparse holes, persistent cursors, and O(1) subtree grafting for merges and streaming uploads.
- **Bounded memory**: Lazy in-memory edits with partial flushes under memory pressure and cooperative cancellation (`StopFlag`).

### Distributed Architecture & Replicated Partitions (`magoidb::partition`, `magoidb::lookup`, `magoidb::block_server`)
- **Message-passing service architecture**: Lookup, block, and partition services never block on I/O or read wall-clock time directly; multi-step work is held as explicit state driven by `tick`, enabling deterministic simulation testing with fault injection.
- **Replicated commit logs**: Each named database is a *partition* with a Raft-style primary-replicated commit log (`.log` tail + append-only `.old` archive). Cluster *shape* is configurable—from `LocalConfig::single()` (1 block server, 1 partition server) to `LocalConfig::default()` (3×3 replication)—and can be resized offline with `admin reshape`.
- **Horizontal scaling model**: Partitions are independent commit-log units with their own primaries and merge workers; strong consistency holds within a partition, while splitting data across partitions scales aggregate write throughput.

### Pluggable Data Models & Collections (`magoidb::model`, `magoidb::collections`)
- **Commit-time merge functions**: Each partition type registers a merge function executed on the primary when concurrent commits race, choosing to accept, merge, or reject.
- **`magoidb::model::named`**: Reference model providing keyed byte records, a hierarchical name catalog, record-level optimistic merging, and conflict-free concurrent append grafting.
- **`magoidb::collections`**: Fixed-width lists, sorted lists/sets/maps, queues, append logs, sequences, and collated string collections stored inside individual records.
- **`magoidb::model::tables`**: Typed relational tables with secondary indexes, unique constraints, collations (`"binary"`, `"nocase"`, or custom), and row-level optimistic merging.
- **Custom models**: Build new partition types directly on `magoidb::model` with shared client-side and merge-side `Snapshot`/`Edit` traits.

### SQL Data Model Layer (`magoidb::sql`, `sqlparse`)
Built strictly on the public API of `magoidb::model::tables`:
- **Strict static typing**: Five types (`INTEGER`, `REAL`, `TEXT`, `BLOB`, `BOOLEAN`) with no implicit coercions (`CAST` is explicit).
- **DDL, DML & Queries**: `CREATE`/`DROP TABLE`, `ALTER TABLE` (`ADD`/`DROP COLUMN`), `CREATE`/`DROP INDEX`, `INSERT`, `UPDATE`, `DELETE` (with `ORDER BY`/`LIMIT`), `SELECT [DISTINCT]`, `INNER`/`LEFT`/`RIGHT`/`CROSS` joins, `GROUP BY`/`HAVING`, `ORDER BY`/`LIMIT`/`OFFSET`, `UNION`/`UNION ALL`, row values, scalar/`EXISTS`/`IN`/`ANY`/`ALL`/`SOME` subqueries, derived tables, `LIKE ... ESCAPE`, 5 aggregates, 17 scalar functions, and `system.*` catalog tables.
- **Cost-based planner & `EXPLAIN`**: Predicate rewriting, `ANALYZE` statistics and range counting, multi-index `AND`/`OR` scans, index skip scans, index-only scans, index-ordered reads and group hops, join ordering, subquery unnesting, safe filter reordering, `EXPLAIN` / `EXPLAIN ESTIMATE`, and statement cancellation / memory limits (`sql::execute_with`).

---

## Quick Start

### Prerequisites
- **Rust** supporting the 2024 edition (Rust 1.85+)

### 1. General-Purpose Storage in Rust (`named` model & snapshots)

```rust
use magoidb::{Engine, LocalConfig, RecordKey, TreeCaps};
use magoidb::model::{self, named};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let config = LocalConfig {
        registry: model::registry(),
        ..LocalConfig::default()
    };
    let engine = Engine::local("data", config)?;
    engine.create_partition("store", named::KIND, TreeCaps::DEFAULT)?;
    let part = engine.partition("store")?;
    let key = RecordKey::from_u128(7);

    // Commit a record.
    let mut tx = named::begin(&part)?;
    tx.put(key, b"hello")?;
    let first = tx.commit()?;

    // Append to it in a second transaction.
    let mut tx = named::begin(&part)?;
    tx.append(key, b" world")?;
    tx.commit()?;

    // Historical snapshots remain readable without locks.
    let old = named::view_at(&part, first.index)?;
    assert_eq!(old.get(key)?, b"hello");
    assert_eq!(named::view(&part)?.get(key)?, b"hello world");
    Ok(())
}
```

### 2. SQL in Rust (`tables` model + `magoidb::sql`)

```rust
use magoidb::{Engine, LocalConfig, TreeCaps};
use magoidb::model::{self, tables};
use magoidb::model::tables::Value;
use magoidb::sql::{self, Params};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let config = LocalConfig {
        registry: model::registry(),
        ..LocalConfig::default()
    };
    let engine = Engine::local("data", config)?;
    engine.create_partition("shop", tables::KIND, TreeCaps::DEFAULT)?;
    let db = tables::Db::new(&engine.partition("shop")?)?;

    let create = sql::prepare(
        "CREATE TABLE users (id INTEGER PRIMARY KEY, name TEXT COLLATE nocase, UNIQUE (name))",
    )?;
    let insert = sql::prepare("INSERT INTO users (id, name) VALUES (1, 'Ann'), (2, 'Bob')")?;
    let query = sql::prepare("SELECT id, name FROM users WHERE name = ?")?;

    let mut tx = db.begin()?;
    sql::execute(&mut tx, &create, &Params::new())?;
    sql::execute(&mut tx, &insert, &Params::new())?;
    tx.commit()?;

    let mut tx = db.begin()?;
    let result = sql::execute(&mut tx, &query, &Params::positional([Value::text("ANN")]))?;
    assert_eq!(result.rows(), [[Value::Integer(1), Value::text("Ann")]]);
    Ok(())
}
```

### 3. Interactive SQL Shell

Launch the embedded SQL shell against a local data directory (created automatically if missing):

```bash
cargo run --release --bin sql -- ./data
```

```sql
CREATE TABLE users (
    id INTEGER PRIMARY KEY,
    name TEXT COLLATE nocase,
    UNIQUE (name)
);
INSERT INTO users (id, name) VALUES (1, 'Ann'), (2, 'Bob');
SELECT id, name FROM users WHERE name = 'ann';
EXPLAIN SELECT id, name FROM users WHERE name = 'ann';
SELECT * FROM system.tables;
\help
\exit
```

Or pass statements directly on the command line:

```bash
cargo run --release --bin sql -- ./data "SELECT id, name FROM users ORDER BY id"
```

---

## Architecture

Modules obey a strict downward dependency hierarchy—no layer below a data model inspects record keys or retries transactions:

```text
  Application / CLI (`sql`) / Optional TCP Server (`magoidb-server`)
                                    │
                          magoidb::sql + sqlparse
                                    │
                  magoidb::model (`tables`, `named`, custom)
                                    │
                           magoidb::collections
                                    │
                             magoidb::engine
                         (engine API & Record B*-Tree)
                                    │
          ┌─────────────────────────┼─────────────────────────┐
          ▼                         ▼                         ▼
    Lookup Service          Partition Service           Block Service
  (cluster metadata,        (replicated commit         (immutable blocks,
   primary election)         logs & merge workers)      scrubbing & sync)
                                    │
                             .log / .old files
```

Key architectural invariants:
- **Distributed design, local transport**: Every service communicates strictly through `transport::Endpoint` messages and `wire` framing, keeping its own directory and state. Moving services across machines requires swapping the in-process transport for a network transport rather than redesigning the services.
- **Immutable block store**: Blocks are never updated in place; edits write new blocks and publish a new tree root.
- **Explicit cluster shapes**: A data directory records its shape (`magoi.shape`) at creation. Resizing a stopped system (for example, from 1 server to 3) is performed offline into a new directory with `admin reshape`.

---

## Repository Layout

| Path | Description |
| --- | --- |
| `src/` | Core `magoidb` crate: `block_store`, `btree`, `block_server`, `lookup`, `partition`, `engine`, `collections`, `model` (`named`, `tables`), `sql`, and CLI binaries (`sql`, `admin`, `load`). |
| `sqlparse/` | Zero-dependency SQL parser crate producing a typed AST with source spans. |
| `sqltests/` | Declarative SQL test suite (`*.sqltest`) covering grammar, expressions, joins, subqueries, indexes, `EXPLAIN`, writes, and transactions. |
| `server/` | Standalone workspace for the optional TCP SQL server (`magoidb-server`, using `rustls` and `ring`), protocol codec, reference Rust client, and canonical wire test vectors (`server/vectors/`). |
| `clients/js/` | Standalone Node.js/TypeScript client binding (`magoidb`) for `magoidb-server`. |
| `docs/` | Client guides (`docs/client/`), operator guides (`docs/operators/`), wire protocol spec (`docs/client-implementors/`), and design plans. |

---

## Extras: TCP SQL Server & Client Bindings

Outside the zero-dependency core workspace, the repository includes a networked SQL server and a Node.js client binding:

- **`magoidb-server` (`server/`)**: A multi-client binary TCP SQL server over `magoidb::sql` featuring TLS 1.3 (required for non-loopback addresses), PBKDF2-authenticated profiles, multiplexed concurrent transactions per connection, window-based row streaming, multi-statement batches, and streaming uploads/downloads for multi-gigabyte `BLOB` values.
- **Wire protocol & test vectors**: Implementors writing clients in other languages can build directly against [docs/client-implementors/sql-protocol.md](docs/client-implementors/sql-protocol.md) and validate framing with [server/vectors/](server/vectors/).
- **Node.js / TypeScript binding (`clients/js/`)**: Requires Node.js 22+ and has zero runtime dependencies. Supports automatic transaction retries, `AsyncIterable` row streaming, batches, large binary transfers, and connection pooling (`magoidb/pool`).

### Running `magoidb-server`

Passwords are always read from standard input, never command-line arguments:

```bash
cd server
cargo build --release

# Create an initial administrator profile in a new data directory
echo secret | ./target/release/magoidb-server profile ./data root

# Start the server (listens on 127.0.0.1:5480 by default)
./target/release/magoidb-server ./data
```

In another terminal, create a database and user profile:

```bash
echo secret | ./target/release/magoidb-server admin 127.0.0.1:5480 --as root create-database shop
printf 'secret\nhers\n' | ./target/release/magoidb-server admin 127.0.0.1:5480 --as root put-profile ann
```

### Connecting from Node.js (`clients/js/`)

```js
import { connect, real } from 'magoidb';

const conn = await connect({
  host: '127.0.0.1',
  profile: 'ann',
  password: 'hers',
});

await conn.run('shop', 'CREATE TABLE stock (id INTEGER PRIMARY KEY, n INTEGER, price REAL)');
await conn.transaction('shop', async (tx) => {
  await tx.execute('INSERT INTO stock (id, n, price) VALUES (?, ?, ?)', [7, 10, real(2.5)]);
  await tx.execute('UPDATE stock SET n = n - 1 WHERE id = ?', [7]);
});

const { rows } = await conn.run('shop', 'SELECT id, n, price FROM stock WHERE id = ?', [7]);
console.log(rows); // [ [ 7, 9, 2.5 ] ]

await conn.close();
```

See [clients/js/README.md](clients/js/README.md) for setup, connection pooling (`magoidb/pool`), row streaming, and large binary uploads.

---

## Building, Testing & Benchmarking

### Core Workspace (`magoidb` and `sqlparse`)

```bash
# Run all unit tests, integration tests, SQL script tests, and doc tests
cargo test

# Run only the declarative SQL test suite (filter with SQLTEST=<substring>)
cargo test -p magoidb sqltest

# Lint and format checks
cargo clippy --all-targets -- -D warnings
cargo fmt --check
```

### CLI & Load Tool

```bash
# Run the load / benchmark tool across all core scenarios (use --help for options)
cargo run --release -- all

# Inspect a data directory's cluster shape or reshape a stopped directory
cargo run --release --bin admin -- shape ./data
cargo run --release --bin admin -- reshape ./data ./data3 --servers 3
```

### SQL Server (`server/`)

`server/` is an independent Cargo workspace so the root workspace remains offline and dependency-free:

```bash
cd server
cargo build --release
cargo test
cargo clippy --all-targets -- -D warnings
cargo fmt --check
```

### Node.js Binding (`clients/js/`)

```bash
cd clients/js
npm install
npm run build
npm test          # builds and runs unit + live magoidb-server tests (requires server built in release mode)
npm run test:unit # protocol vector and unit tests only
```

---

## Notable Limitations

Beyond being an experimental system with no on-disk or wire backward compatibility yet:

- **Single-process execution**: Although the services are designed for a distributed deployment, all services currently run on threads inside one process sharing one local disk.
- **History is kept by default**: Every version is retained indefinitely until a retention policy is configured, so disk usage grows with each commit. The commit log itself is never truncated: each commit permanently appends 69 bytes to its partition's `.old` file.
- **No rollback**: Historical versions are read-only; none can be promoted back to the current head.
- **SQL features not implemented**: Views, triggers, foreign keys, `CHECK` constraints, `CREATE TABLE ... DEFAULT`, auto-increment / generated keys, `ON CONFLICT` / `RETURNING`, `WITH` (CTEs), `INTERSECT` / `EXCEPT`, `FULL JOIN`, window functions, `CASE`, `||` / `%` operators (use `concat()` / `mod()`), and external (larger-than-memory) sorts or aggregations. See [docs/client/sql.md](docs/client/sql.md) (section 9) and [docs/remaining_work.md](docs/remaining_work.md) for the full list.

---

## Documentation

- **Client Guides**
  - [Introduction & Core Concepts](docs/client/introduction.md)
  - [Transactions & Retry Loops](docs/client/transactions.md)
  - [Merge Functions & Custom Data Models](docs/client/merge-functions.md)
  - [Collections (`magoidb::collections`)](docs/client/collections.md)
  - [Table Model (`magoidb::model::tables`)](docs/client/tables.md)
  - [SQL Dialect & Query Planner Reference (`magoidb::sql`)](docs/client/sql.md)
- **Operations & Networking**
  - [Operator Guide: Shapes, Backups & Reshaping](docs/operators/operations.md)
  - [Operator Guide: Running `magoidb-server`](docs/operators/sql-server.md)
  - [SQL Wire Protocol Specification](docs/client-implementors/sql-protocol.md) & [Test Vectors](server/vectors/)
  - [Node.js Client Guide (`magoidb`)](clients/js/README.md)
- **Internals**
  - [SQL Parser Grammar (`sqlparse`)](docs/sqlparse.md)
  - [SQL Test Suite Format (`sqltest`)](docs/sqltest.md)
  - [Remaining Work & Design Roadmap](docs/remaining_work.md)

---

## License

Licensed under the [MIT No Attribution License (MIT-0)](LICENSE).
