# magoidb-server

`magoidb-server` is the standalone TCP SQL server for [MagoiDB](../README.md). It exposes the embedded `magoidb::sql` engine over a length-prefixed binary wire protocol, with TLS encryption, password-authenticated accounts, multiplexed transactions, row streaming, and streaming transfers for large binary values.

This crate is a standalone Cargo workspace with its own `Cargo.lock`. Keeping it separate lets the root `magoidb` and `sqlparse` crates remain offline and free of external dependencies. `magoidb-server` depends only on `magoidb`, `rustls`, and `ring`.

> **Warning — Experimental:** MagoiDB and `magoidb-server` are built for exploration and learning, not production use. Storage formats and the wire protocol change in place with no backward compatibility.

---

## Features

- **Multiplexed connections**: One TCP connection can hold multiple concurrent SQL transactions, each running on its own worker thread from a bounded pool.
- **Transport security**: TLS is powered by `rustls`. Any listener bound to a non-loopback address requires a TLS certificate and refuses to start without one.
- **Profiles and administration**: User accounts, called *profiles*, are stored with PBKDF2-SHA256 password hashes (600,000 iterations) in the reserved `_server` partition. Administrators manage profiles, databases, storage reports, version retention, and shutdown over the wire.
- **Row streaming and batches**: Query results stream in bounded windows controlled by the client (`Fetch`). Multi-statement batches run sequentially inside a transaction and return their results together.
- **Large binary values**: Multi-gigabyte `BLOB` values stream into the server through windowed uploads and stream back out without holding the full payload in memory.
- **Cooperative cancellation and limits**: Clients can cancel in-flight statements without dropping the connection. Connection, transaction, memory, queue, and timeout limits are enforced per server and reported to clients in the `Welcome` message.
- **Reference client and test vectors**: The crate ships a blocking Rust client (`magoidb_server::client`) and canonical wire test vectors in [`vectors/`](vectors/) for validating client implementations in other languages.

---

## Quick Start

### Prerequisites

- **Rust** supporting the 2024 edition (Rust 1.85 or later).

### 1. Build the server

Run Cargo commands from inside the `server/` directory:

```bash
cd server
cargo build --release
```

This builds `target/release/magoidb-server`.

### 2. Create the initial administrator and start the server

Create the first administrator profile while the server is stopped, then start listening on the data directory. If the directory is missing or empty, `magoidb-server` initializes a new single-node system (one block server and one partition server).

```bash
# Create an administrator profile named "root"
echo secret | ./target/release/magoidb-server profile ./data root

# Start the server (listens on 127.0.0.1:5480 by default)
./target/release/magoidb-server ./data
```

Passwords are always read from standard input, one per line. They are never passed as command-line arguments.

### 3. Create a database and an application profile

In a second terminal, use the `admin` subcommand to create a database and a non-administrator profile:

```bash
echo secret | ./target/release/magoidb-server admin 127.0.0.1:5480 --as root create-database shop
printf 'secret\nhers\n' | ./target/release/magoidb-server admin 127.0.0.1:5480 --as root put-profile ann
```

For `put-profile`, the first line of standard input is the administrator's password and the second line is the new profile's password. While `magoidb-server` is running, it owns the data directory exclusively. Make live changes through `magoidb-server admin`.

### 4. Stop the server cleanly

```bash
echo secret | ./target/release/magoidb-server admin 127.0.0.1:5480 --as root stop
```

The server stops accepting new transactions, waits up to 10 seconds for open transactions to finish, cancels any remaining statements, waits for in-flight commits to finish, and exits.

---

## CLI Reference

```text
magoidb-server DIR [--listen ADDRESS] [--cert FILE --key FILE]
magoidb-server profile DIR NAME
magoidb-server admin ADDRESS --as NAME [--ca FILE] COMMAND
```

The program exits with status `1` on a runtime failure and status `2` on invalid command-line arguments.

### Server Options

| Option | Description |
| --- | --- |
| `--listen ADDRESS` | TCP bind address. Defaults to `127.0.0.1:5480`. |
| `--cert FILE` | PEM-encoded TLS certificate chain. Must be paired with `--key`. |
| `--key FILE` | PEM-encoded TLS private key. Must be paired with `--cert`. |

### Offline Profile Command

`magoidb-server profile DIR NAME` creates or updates an enabled administrator profile in a stopped data directory `DIR`. It reads the password from standard input. Use this command to bootstrap a new directory or recover from a lost administrator password.

### Online Admin Commands

Run as `magoidb-server admin ADDRESS --as NAME [--ca FILE] COMMAND`. Pass `--ca FILE` to enable TLS and verify the server certificate against the PEM certificate authority in `FILE`.

| Command | Description |
| --- | --- |
| `profiles` | Lists all profiles, marking administrators and disabled accounts. |
| `put-profile NAME [FLAGS]` | Creates or updates a profile. Flags: `--admin`, `--disabled`, `--keep-password`. |
| `drop-profile NAME` | Deletes a profile. Refused if it is the last enabled administrator. |
| `create-database NAME` | Creates a new SQL database (a `tables` partition). |
| `space` | Prints the latest storage usage breakdown from the background sweeper. |
| `retention [FLAGS]` | Shows or updates version retention policies. Flags: `--database NAME`, `--versions 90d\|36h\|forever`, `--at-least N`, `--snapshots 1d:180d:10\|none`, `--yes`. |
| `stop` | Gracefully drains open transactions and shuts the server down. |

`put-profile` sets both the administrator and disabled flags on every call. Updating an existing administrator without `--admin` makes it an ordinary profile. Updating a disabled profile without `--disabled` enables it.

`retention` previews how many historical versions would be dropped unless `--yes` is given. Dropped versions are deleted permanently.

---

## TLS

Binding to any address other than loopback requires TLS because passwords travel over the connection. Start the server with a PEM certificate chain and private key:

```bash
./target/release/magoidb-server ./data \
  --listen 0.0.0.0:5480 \
  --cert server.pem \
  --key server.key
```

Connect administrative commands using `--ca` with the signing certificate authority:

```bash
echo secret | ./target/release/magoidb-server admin db.example:5480 --as root --ca ca.pem profiles
```

The hostname or IP address in `ADDRESS` must match a Subject Alternative Name in the server certificate. See [docs/operators/sql-server.md](../docs/operators/sql-server.md) for OpenSSL commands to generate a certificate authority and server certificate.

---

## Embedding as a Rust Library

`magoidb-server` also exposes a library crate (`magoidb_server`) for embedding the TCP server or using its wire codec and blocking client in Rust programs.

```rust
use std::net::TcpListener;

use magoidb::engine::{Engine, LocalConfig};
use magoidb::model;
use magoidb_server::{Config, Server};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let config = Config::default();
    let mut system = LocalConfig::single();
    system.registry = model::registry();
    system.settings.max_idle_sets = config.limits.transactions;

    let engine = Engine::local("data", system)?;
    let listener = TcpListener::bind("127.0.0.1:5480")?;
    let server = Server::start(engine, listener, config)?;
    server.wait();
    Ok(())
}
```

Set `system.settings.max_idle_sets` to at least `config.limits.transactions` so concurrent transactions reuse idle client sets cleanly.

### Public Modules

| Module | Description |
| --- | --- |
| `magoidb_server` | `Server`, `Config`, and `Limits` for starting, configuring, and stopping a server. |
| `magoidb_server::client` | Blocking Rust `Client` for connecting to a server, running SQL, and sending admin requests. |
| `magoidb_server::protocol` | Wire message types, error codes, and frame encoding/decoding with no I/O. |
| `magoidb_server::profiles` | Administrator bootstrap helpers and profile partition constants (`_server`, `ITERATIONS`). |
| `magoidb_server::stream` | Full-duplex `Reader` and `Writer` split over plain TCP or `rustls` TLS sockets. |

---

## Default Limits

Resource limits are fields of `magoidb_server::Limits` and are not exposed as CLI flags. Client-relevant limits are advertised in the `Welcome` message after the handshake.

| Field | Default | Description |
| --- | --- | --- |
| `connections` | `256` | Maximum concurrent client connections. |
| `transactions` | `64` | Maximum open transactions across the server. |
| `transactions_each` | `32` | Maximum open transactions on a single connection. |
| `requests` | `64` | Maximum queued requests waiting on one transaction. |
| `request_bytes` | `64 MiB` | Queued request byte threshold before rejecting further requests. |
| `login` | `10 s` | Time allowed to complete login after connecting. |
| `idle_transaction` | `5 min` | Time a transaction may stay open with no request. |
| `idle_connection` | `10 min` | Time a connection may stay idle with nothing running. |
| `write` | `30 s` | Maximum time a write may block waiting on a slow client. |
| `stop` | `10 s` | Maximum time graceful shutdown waits for open transactions. |
| `memory` | `128 MiB` | Memory limit for rows buffered by one statement. |
| `results` | `64 MiB` | Memory limit for buffered results held by one transaction. |
| `loaded` | `64 MiB` | Largest binary value a statement will materialize in memory. |
| `uploads` | `4` | Maximum concurrent large-value uploads per connection. |
| `ahead` | `1 MiB` | Unacknowledged upload bytes a client may send ahead. |
| `upload` | `u64::MAX` | Maximum size of a single upload (no limit by default). |

One engine-level limit also applies: uncommitted blocks are retained for 24 hours by default (`LocalConfig::reclaim.unfinished_for`). Transactions or uploads whose first write is older than 24 hours fail with `Expired` or `UploadExpired`.

---

## Crate Layout

| Path | Description |
| --- | --- |
| `src/main.rs` | `magoidb-server` CLI binary (server startup, `profile`, and `admin` commands). |
| `src/lib.rs` | `Server`, `Config`, `Limits`, shared database handles, concurrency permits, and shutdown phases. |
| `src/session.rs` | Per-connection reader loop, request dispatch, cancellation, and idle timeouts. |
| `src/worker.rs` | Per-transaction execution loop, result streaming, batching, and commit handling. |
| `src/outgoing.rs` | Bounded per-connection outgoing frame queue with backpressure at 1 MiB. |
| `src/pool.rs` | Worker thread pool shared by transactions, uploads, and administrative tasks. |
| `src/uploads.rs` | Windowed large-value upload tracking and reference management. |
| `src/profiles.rs` | `_server` profile table, PBKDF2 hashing, and authorization checks. |
| `src/failures.rs` | Mapping from `magoidb` engine, table, and SQL errors to protocol error codes. |
| `src/stream.rs` | Non-blocking tick-polled `Reader` and `Writer` over plain TCP and TLS. |
| `src/protocol.rs`, `src/protocol/` | Binary frame codec, message definitions, and protocol error codes. |
| `src/client.rs` | Blocking reference client used by the CLI and integration tests. |
| `vectors/` | Canonical hexadecimal frame test vectors (`client.txt`, `server.txt`) for cross-language clients. |
| `tests/` | Process-level tests (`program.rs`), test certificates (`certs/`), and manual measurement harnesses (`sockets.rs`, `large_values.rs`, `measure.rs`). |

---

## Building, Testing & Wire Vectors

The root workspace commands do not build or test `server/`. Always run these commands from `server/`:

```bash
cd server

# Run unit tests, protocol vector checks, and process tests
cargo test

# Lint and formatting checks
cargo clippy --all-targets -- -D warnings
cargo fmt --check
```

### Wire Test Vectors

`vectors/client.txt` and `vectors/server.txt` record the exact wire bytes of every client and server message. When a protocol message or error code changes, regenerate the vectors and update both the protocol specification and the Node.js client in the same change:

```bash
VECTORS_BLESS=1 cargo test protocol
```

### Soak and Manual Measurement Tests

- Set `SOAK_SECONDS` to lengthen the soak test when running `cargo test`.
- `tests/sockets.rs`, `tests/large_values.rs` (configured with `LARGE_MIB`), and `tests/measure.rs` are marked `#[ignore]` and run manually with `cargo test --release --test <name> -- --ignored --nocapture`.

---

## Documentation

- [Operator Guide: Running `magoidb-server`](../docs/operators/sql-server.md) — full operational reference, TLS setup, and large-value guidance.
- [Operator Guide: Shapes, Backups & Reshaping](../docs/operators/operations.md) — cluster shapes, offline reshaping, backups, and version retention.
- [SQL Wire Protocol Specification](../docs/client-implementors/sql-protocol.md) — complete framing, message, and error code specification for client authors.
- [SQL Dialect Reference](../docs/client/sql.md) — SQL syntax, types, functions, and query planner behavior.
- [Node.js Client (`clients/js/`)](../clients/js/README.md) — official JavaScript/TypeScript client library for `magoidb-server`.
- [Design Plan](../docs/sql-server-plan.md) — architecture notes and design rationale.

---

## License

Licensed under the [MIT No Attribution License (MIT-0)](../LICENSE).
