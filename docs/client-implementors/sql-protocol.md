# SQL Wire Protocol Specification

This document specifies the binary TCP wire protocol spoken between `magoidb-server` and custom SQL clients in any language.

- **Server setup and operations:** `docs/operators/sql-server.md`
- **Supported SQL dialect:** `docs/client/sql.md`
- **Design rationale:** `docs/sql-server-plan.md`
- **Reference code:** `server/src/protocol.rs` and `server/src/protocol/` (wire codec and types); `server/src/client.rs` (reference client)

### Test Vectors

`server/vectors/client.txt` and `server/vectors/server.txt` contain canonical test vectors covering every message type. Each entry consists of a human-readable description line followed by the exact frame bytes encoded in lowercase hexadecimal. Validate your encoder and decoder against these vectors before testing against a live server.

---

## 1. Connection Lifecycle

```text
Client                                        Server
------                                        ------
Hello    (req=1, tx=0)                -->
                                      <--     Welcome   (req=1, tx=0)
Login    (req=2, tx=0, "ann", ...)    -->
                                      <--     Ok        (req=2, tx=0)

Begin    (req=3, tx=1, "shop")        -->
Execute  (req=4, tx=1, UPDATE ...)    -->
Commit   (req=5, tx=1)                -->
                                      <--     Began     (req=3, tx=1)
                                      <--     Done      (req=4, tx=1, changed=1)
                                      <--     Committed (req=5, tx=1, index=...)
```

1. **Connect (and perform TLS handshake).** Open a TCP connection to the server. If the server is configured with a TLS certificate, immediately perform a TLS 1.3 handshake. Servers without a TLS certificate only bind to loopback addresses.
2. **Send `Hello` and wait for `Welcome`.** **Do not send `Login` until `Welcome` is received.** Waiting ensures that a client mistakenly speaking plaintext to a TLS-enabled port fails during the handshake rather than leaking its password.
3. **Authenticate with `Login`.** Send `Login` with a profile name and password. If the server replies with `LoginFailed` (`200`), the client may retry `Login`. Authentication must succeed within 10 seconds of connecting, or the server closes the connection with `Idle` (`508`).
4. **Send normal requests.** After `Login` succeeds (`Ok`), the connection is open for transactions, uploads, and administrative commands.
5. **Keep a quiet connection open with `Ping`.** If the client sends no frame for **10 minutes** (the `idle_connection` limit in `Welcome`) and no request is waiting for its answer, the server sends `Goodbye` with code `Idle` (`508`) and closes the connection. This applies even while transactions are open. Any frame from the client restarts the time, so a connection kept for later use needs a `Ping` well within it.

**Protocol version:** The protocol has a single fixed version (`1`) with no version negotiation. Sending any other version causes the server to respond with `Version` (`101`) and close the connection.

**TCP half-close:** Keep the write half of the TCP socket open until the last expected response has been received. If the client shuts down its sending half (sends TCP `FIN`), the server treats the client as disconnected and rolls back all open transactions.

---

## 2. Framing and Wire Encoding

Every message in both directions is sent as a length-prefixed binary frame:

```text
+------------+---------+-------------+-----------------+-----------------+
| length u32 | kind u8 | request u32 | transaction u32 | body (variable) |
+------------+---------+-------------+-----------------+-----------------+
   4 bytes     1 byte      4 bytes         4 bytes          0..N bytes
```

All multi-byte integers are **little-endian**.

- **`length`** is the byte length of everything following the `length` field itself: the 9-byte header (`kind` + `request` + `transaction`) plus the body.
  - Minimum length: **9 bytes** (an empty body).
  - Maximum length: **64 MiB** (`67,108,864` bytes) after login, or **4 KiB** (`4,096` bytes) before login completes.
  - Frames shorter than 9 bytes or exceeding the limit are rejected with `Malformed` (`100`), closing the connection.
- **Exact body boundaries:** Decoders must consume the entire body. Trailing unread bytes or truncated payloads are rejected with `Malformed` (`100`).

### Primitive Types

| Notation | Encoding |
| --- | --- |
| `u8`, `u16`, `u32`, `u64` | Unsigned little-endian integer. |
| `i64` | Signed 64-bit little-endian two's-complement integer. |
| `flag` | Single `u8`: `0` = false, `1` = true. Any other value is `Malformed`. |
| `bytes` | `u32` byte length followed by that many raw bytes. |
| `text` | `bytes` whose payload must be valid UTF-8. |
| `list<T>` | `u32` item count followed by that many consecutive `T` elements. |
| `value` | Tagged value encoding (see Section 4). |

### Header Fields

**`request`** is a non-zero, client-assigned identifier used to correlate a request with its responses. The server echoes this value in every response belonging to the request. An ID must be unique among all currently in-flight requests, and may be reused once the request's final response has been received. (Exceptions: `Data` and `Finish` reuse their parent `Upload`'s request ID; `Cancel` does not register as in-flight and its `request` field is ignored, with `0` used by convention; unsolicited server messages `Ended` and `Goodbye` carry `request = 0`.)

**`transaction`** is a client-assigned identifier for a transaction, or `0` for non-transactional requests. Every new transaction (`Begin`, or a `Batch` starting with `Begin`) must use a **strictly greater** `transaction` ID than all previously started transactions on the connection. This guarantees that a delayed or pipelined request for an ended transaction can never accidentally target a newer one.

### Ordering, Concurrency, and Pipelining

- **Within a transaction:** Requests sharing the same `transaction` ID execute strictly in the order sent, and their responses arrive in that same order.
- **Across transactions:** Requests for different transactions may run concurrently, and their responses (including individual `Rows` frames of streaming queries) may arrive in any order.
- **Non-transactional requests (`transaction = 0`):** Execute independently alongside active transactions.
- **Pipelining and queue limits:** Because intra-transaction ordering is guaranteed, clients may pipeline requests for a transaction without waiting for prior responses. Each transaction's queue has two limits, both advertised in `Welcome`: `requests` (default **64**) waiting requests, and `request_bytes` (default **64 MiB**) of their bodies. Once either limit is reached, additional requests for that transaction are rejected with `TooManyRequests` (`506`). The byte limit is checked before a request is added: once the waiting bodies total `request_bytes` or more, even a request with an empty body is rejected, while a request that takes the total past the limit is accepted.

---

## 3. Client Messages

| Kind | Message | Body | Typical Response(s) |
| --- | --- | --- | --- |
| 1 | `Hello` | magic `DBSQ` (4 raw bytes: `0x44 0x42 0x53 0x51`), `version: u16` (`1`), `client: text` | `Welcome` |
| 2 | `Login` | `profile: text`, `password: text` | `Ok` |
| 3 | `Ping` | *(empty)* | `Ok` |
| 4 | `Begin` | `database: text` | `Began` |
| 5 | `Execute` | `sql: text`, `references: flag`, `window: u32`, `timeout_ms: u32`, `positional: list<value>`, `named: list<(text, value)>` | Query: `Columns`, zero or more `Rows`, then `Done` or `Paused`. Non-query: `Done`. |
| 6 | `Fetch` | `of: u32` (`Execute` request ID), `window: u32` | Zero or more `Rows`, then `Done` or `Paused` |
| 7 | `Discard` | `of: u32` (request ID of an `Execute`, or with `transaction = 0`, of an `Upload`) | `Ok` |
| 8 | `Upload` | `database: text` | Periodic `More` frames, then `Uploaded` (Section 7) |
| 9 | `Data` | `chunk: bytes` | *(none; carries the parent `Upload`'s `request` ID)* |
| 10 | `Finish` | *(empty)* | *(none of its own; carries the parent `Upload`'s `request` ID)* |
| 11 | `Read` | `id: u64`, `offset: u64`, `length: u32` | `Data` (Section 7) |
| 12 | `Commit` | `unless_failed: flag` | `Committed` |
| 13 | `Rollback` | *(empty)* | `Ok` |
| 14 | `Resume` | *(empty)* | `Committed` or commit error (Section 6) |
| 15 | `Batch` | `parts: list<part>` (Section 5) | Each part's response(s), in order |
| 16 | `Cancel` | `of: u32` (target request ID) | *(none; the target request receives its own terminal response)* |
| 32 | `CreateDatabase` | `name: text` | `Ok` |
| 33 | `PutProfile` | `name: text`, `has_password: flag`, `[password: text if has_password == 1]` *(if `0`, preserves existing password)*, `admin: flag`, `enabled: flag` | `Ok` |
| 34 | `DropProfile` | `name: text` | `Ok` |
| 35 | `ListProfiles` | *(empty)* | `Profiles` |
| 36 | `Stop` | *(empty)* | `Ok`, followed by unsolicited `Goodbye` once the server stops |
| 37 | `GetSpace` | *(empty)* | `Space` |
| 38 | `Retention` | `has_database: flag`, `[database: text if has_database == 1]`, `has_versions: flag`, `[versions: u64 if has_versions == 1]`, `has_at_least: flag`, `[at_least: u64 if has_at_least == 1]`, `has_snapshots: flag`, `[snapshots if has_snapshots == 1]`, `apply: flag` | `Retentions` |

Messages with kind **32 and above** are administrative commands.

Any request may receive an `Error` response instead of its normal response; `Error` is always the **final** response for that request. For multi-frame responses, `Error` can arrive mid-stream — for example, a query cancelled while streaming may emit `Columns`, some `Rows` frames, and finally `Error`.

### Message Details

#### `Execute`, `Fetch`, and `Discard`

- **Parameters:** `positional` supplies values for `?1`, `?2`, ... (a bare `?` takes the next sequential index). `named` supplies `(name, value)` pairs where `name` includes its SQL prefix (e.g., `:a`). A single client frame may contain at most `1,048,576` (`2^20`) values in total.
- **Row streaming (`window` and `Fetch`):** `window` sets the approximate byte budget of rows to send before pausing with `Paused` (at least one row is always sent if any remain). A `window` of `0` sends the entire result set without pausing. Remaining rows stay buffered on the server until retrieved via `Fetch`, which specifies the original `Execute`'s request ID in `of`. Responses to `Fetch` carry the `Fetch`'s own `request` ID. This allows a slow consumer to pace row delivery without stalling other transactions on the same connection.
- **Releasing held state (`Discard`):** Sending `Discard` with an `Execute`'s request ID releases any buffered unfetched rows and any held BLOB references for that statement. Reusing that request ID in a later `Execute` or `Batch` within the same transaction also releases the previous statement's held state.
- **Result buffer limit:** Each transaction may hold up to **64 MiB** (or the `results` limit in `Welcome`) of unfetched results across all paused queries. Exceeding this limit fails with `ResultTooLong` (`503`). Active BLOB references (Section 7) also count against this limit until released via `Discard`.
- **Statement timeout (`timeout_ms`):** Stops statement execution after `timeout_ms` milliseconds (`0` disables the timeout). The clock starts when the statement begins executing (not when it is queued) and is checked on a ~250 ms server tick.

#### `Cancel`

- Cancels the request identified by `of` at any stage — whether queued, executing, or streaming results.
- If the target request has already completed or does not exist, `Cancel` has no effect.
- `Cancel` expects no response and does not reserve a request ID; its header `request` field is ignored (`0` in the test vectors).
- If an `Execute` or `Fetch` is cancelled while streaming rows, all remaining unsent rows are discarded. Any BLOB references already sent to the client remain valid until released with `Discard` (or until the transaction ends).

#### `Commit` and `Rollback`

- A transaction that remains open with no requests for **5 minutes** (the `idle_transaction` limit in `Welcome`) is aborted by the server, which sends an unsolicited `Ended` message with code `Idle` (`508`).

---

#### `Retention` and `GetSpace`

By default, databases retain all historical versions indefinitely. `Retention` inspects or updates version retention policies and snapshot schedules.

- `versions`: Duration to retain all historical versions, in milliseconds. `0xFFFF_FFFF_FFFF_FFFF` (`u64::MAX`) means forever.
- `at_least`: Minimum number of versions retained regardless of age.
- `snapshots`: Encoded as `is_some: flag`, `[every: u64, keep: u64, at_least: u64 if is_some == 1]`. Setting `is_some = 0` disables snapshots and drops any existing ones.
  - Each snapshot is the latest version at a multiple of `every` milliseconds since 1970-01-01 UTC (e.g., `86,400,000` selects each UTC midnight).
  - `keep` is how long snapshots are retained (in milliseconds, or `u64::MAX` for forever), and `at_least` is the minimum number of snapshots retained regardless of age.
  - While `versions` is `u64::MAX`, every version is already retained, so no snapshots are added or dropped.
- Any omitted field keeps its current value.
- Omitting `database` applies the request to every existing database and sets the default for newly created databases.
- With `apply = 0`, nothing is changed and the response previews how many versions would be kept and dropped. With `apply = 1`, the policy is applied; newly expired versions are permanently dropped within minutes.
- A `versions` duration shorter than the uncommitted-data protection window (**24 hours** by default) fails with `WindowTooShort` (`207`) and changes nothing.
- A snapshot interval (`every`) shorter than one hour fails with `SnapshotsTooClose` (`208`) and changes nothing.

`GetSpace` returns the server's most recently computed storage usage breakdown. Its lists remain empty until the first background scan completes, roughly one minute after startup.

Both `Retentions` and `Space` include `_server`, the internal database that stores user profiles.

## 4. Value Encoding

Every value is encoded as a 1-byte `tag` followed by a type-specific payload:

| Tag | Type | Payload | Notes |
| --- | --- | --- | --- |
| 0 | `NULL` | *(empty)* | |
| 1 | `INTEGER` | `i64` | Signed 64-bit little-endian integer. |
| 2 | `REAL` | `u64` | IEEE 754 binary64 (double) bit pattern, little-endian. |
| 3 | `TEXT` | `text` | UTF-8 string. |
| 4 | `BLOB` | `bytes` | Raw byte array. |
| 5 | `FALSE` | *(empty)* | Boolean false. |
| 6 | `TRUE` | *(empty)* | Boolean true. |
| 7 | `Upload` | `request: u32` | **Parameters only.** References a completed `Upload` by its request ID. |
| 8 | `Reference` | `id: u64`, `length: u64` | **Results only.** Handle to a large server-side BLOB (Section 7). Rejected as `Malformed` if sent as a parameter. |

**Strict typing:** Types are strict — `INTEGER` and `REAL` are distinct and never implicitly converted. Languages with a single numeric type must explicitly choose which tag to emit when encoding parameters. Languages whose default number type is an IEEE 754 double (53-bit integer precision) must decode `INTEGER` values into a full 64-bit integer type (e.g., `BigInt` in JavaScript) to avoid precision loss.

---

## 5. Server Messages

| Kind | Message | Body |
| --- | --- | --- |
| 128 | `Welcome` | `version: u16`, `frame: u32`, `transactions: u32`, `requests: u32`, `results: u64`, `ahead: u32`, `upload: u64`, `uploads: u32`, `server_transactions: u32`, `request_bytes: u64`, `idle_transaction: u32`, `idle_connection: u32` |
| 129 | `Ok` | *(empty)* |
| 130 | `Began` | *(empty)* |
| 131 | `Columns` | `list<(name: text, type: u8)>` |
| 132 | `Rows` | `rows: u32`, `columns: u32`, followed by `rows * columns` `value`s in row-major order |
| 133 | `Done` | `changed: u64` (number of rows modified; `0` for queries) |
| 134 | `Paused` | *(empty)* |
| 135 | `More` | `taken: u64` (cumulative upload bytes acknowledged so far) |
| 136 | `Uploaded` | `length: u64` (total byte length of the completed upload) |
| 137 | `Data` | `chunk: bytes` |
| 138 | `Committed` | `index: u64` (commit index in the database's log) |
| 139 | `Profiles` | `list<(name: text, admin: flag, enabled: flag)>` |
| 140 | `Error` | `Failure` (terminal error for a request) |
| 141 | `Ended` | `Failure` (unsolicited, `request = 0`: server terminated the transaction in `transaction`) |
| 142 | `Goodbye` | `Failure` (unsolicited, `request = 0`, `transaction = 0`: server is closing the connection) |
| 143 | `Space` | `groups: list<group>`, `databases: list<database>` (see below) |
| 144 | `Retentions` | `databases: list<(name: text, retention, kept_from: u64, since: u64, kept: u64, dropped: u64, kept_snapshots)>`, `has_later: flag`, `[later: retention if has_later == 1]` |

**`Welcome` fields:**
- `version`: Protocol version (`1`).
- `frame`: Maximum frame length in bytes (excluding the 4-byte `length` prefix).
- `transactions`: Maximum concurrent open transactions allowed on this connection.
- `requests`: Maximum queued requests per transaction.
- `results`: Maximum buffered unfetched result bytes per transaction.
- `ahead`: Maximum unacknowledged upload bytes allowed ahead of the latest `More`.
- `upload`: Maximum allowed upload size in bytes (`0xFFFF_FFFF_FFFF_FFFF` / `u64::MAX` means no limit).
- `uploads`: Maximum concurrent uploads on this connection. They do not count toward `transactions`.
- `server_transactions`: Maximum concurrent open transactions on the whole server, shared by every client. Running uploads count toward it. It is the total, not the number currently free, so a client that stays within it can still be refused.
- `request_bytes`: Total bytes of request bodies waiting for one transaction at which the next request is rejected (Section 2).
- `idle_transaction`: Milliseconds a transaction may stay open with no request, and an upload with no `Data`, before the server ends it.
- `idle_connection`: Milliseconds a connection may go without a frame from the client while no request is waiting for its answer, before the server closes it.

For both times, `0xFFFF_FFFF` (`u32::MAX`) means no limit that matters.

**`Columns` type codes:** `0` = untyped expression, `1` = `INTEGER`, `2` = `REAL`, `3` = `TEXT`, `4` = `BLOB`, `5` = `BOOLEAN`.

**`Rows` validation:** If `rows > 0`, `columns` must be non-zero.

**`Retentions` and `Space`:** A `retention` encodes `versions: u64`, `at_least: u64`, `snapshots` (using the same layout as in `Retention`). `kept_snapshots` encodes `count: u64`, `oldest: u64`, `since: u64` — the number of snapshots retained before `kept_from`, plus the commit index and timestamp of the oldest snapshot (all `0` when there are none). All timestamps are milliseconds since 1970-01-01 UTC, and all byte counts represent a single replica.

- In `Retentions`, `kept_from` is the commit index of the oldest retained version (`0` if no version has been dropped), and `since` is its commit timestamp (`0` when `kept_from == 0`); `Space` uses the same definitions. `kept` and `dropped` count versions that modified data, and `kept` excludes snapshots. `later` is the default retention policy for future databases, present only when the request omitted `database`.
- A `group` in `Space` represents a set of databases sharing block files: `group: u32`, `protected_from: u64`, `live: u64`, `old: u64`, `unfinished: u64`, `dead: u64`, `given_back: u64`, `has_looked_at: flag`, `[looked_at: u64]`, `has_held_by: flag`, `[held_by: text]`, `has_stopped: flag`, `[stopped: text]`.
  - `live`: Bytes referenced by the current head versions.
  - `old`: Bytes referenced only by historical versions.
  - `unfinished`: Unreferenced bytes that may still belong to open transactions or uploads; blocks from ID `protected_from` onward are protected for in-flight work.
  - `dead`: Unreferenced bytes eligible for reclamation. `given_back` is the cumulative bytes reclaimed so far.
  - `held_by`: Optional reason reclamation is currently paused (for example, an unavailable server). `stopped` reports an internal fault that halted reclamation until an operator restarts the group.
- A `database` in `Space` encodes `name: text`, `group: u32`, `log: u64`, `looked_at: u64`, `live: u64`, `retention`, `kept_from: u64`, `since: u64`, `kept: u64`, `kept_snapshots`. `log` is the total number of entries in the database's commit log, and `looked_at` is how many entries the sweeper has scanned.

### Failure Payload

`Error`, `Ended`, and `Goodbye` all share the `Failure` body layout:

| Field | Type | Description |
| --- | --- | --- |
| `code` | `u16` | Numeric error code (Section 8). |
| `flags` | `u8` | Bitmask (only bits 0 and 1 are valid; values `> 3` are `Malformed`). |
| `text` | `text` | Human-readable error description. |
| `has_span` | `flag` | `1` if a source span follows, `0` otherwise. |
| `span` *(optional)* | `start: u32`, `end: u32` | Present only when `has_span == 1`. Byte range in the SQL text. |
| `details` | `list<(name: text, value: text)>` | Structured key-value metadata for programmatic handling. |

- **Bit 0 (`0x01`, `ended`):** The transaction has ended (or was never opened). When this bit is **not** set, the transaction remains open and usable — **a failed statement does not terminate its transaction**.
- **Bit 1 (`0x02`, `retry`):** Retrying the transaction from `Begin` (or retrying an `Upload`) may succeed.
- **Source `span`:** `start` and `end` are **UTF-8 byte offsets** into the SQL string. Languages that index strings in UTF-16 code units (such as JavaScript, Java, or C#) must convert these byte offsets before highlighting or placing carets.
- **Standard `details` keys:** `table`, `index`, `column`, `name`, `found` (comma-separated types encountered for `Type` errors), and `part` (0-based index of the failing part in a `Batch`).

### Batches

A `Batch` frame bundles up to **1,000** operations into a single request (more than 1,000 parts is `Malformed`). Each part consists of a `kind: u8` — `Begin` (`4`), `Execute` (`5`), `Commit` (`12`), or `Rollback` (`13`) — immediately followed by the exact same body layout as the standalone message.

```text
Client                                        Server
------                                        ------
Batch (req=1, tx=1)
  Begin   "shop"
  Execute "UPDATE stock SET n = n - 1 WHERE id = ?"      [7]
  Execute "INSERT INTO orders (id, item) VALUES (?, ?)"  [90, 7]
  Commit  unless_failed=false         -->
                                      <--     Began     (req=1, tx=1)
                                      <--     Done      (req=1, tx=1, changed=1)
                                      <--     Done      (req=1, tx=1, changed=1)
                                      <--     Committed (req=1, tx=1, index=...)
```

- **Part placement:** `Begin` may appear only as the first part; `Commit` and `Rollback` may appear only as the last part. Any of them may be omitted.
- **Upfront validation:** All part positions and SQL statements are parsed and validated before the first part executes.
- **Fail-fast execution:** Execution halts at the first failing part. The server emits the responses for all preceding successful parts followed by a single `Error` whose `part` detail gives the 0-based index of the failing part. A trailing `Commit` will never execute after an earlier part fails.
- **Transaction remains open on failure:** Unless the `Error` has the `ended` flag (`0x01`) set, the transaction stays open with the effects of all earlier successful parts intact. The client may fix the issue and continue, or send `Rollback`.
- **Delivery and pagination:** All responses for the batch are sent after the entire batch finishes running. Query results inside a batch are always sent in full (`window` is effectively `0`).
- **BLOB references in batches:** Setting `references = 1` is rejected (`Invalid`) in any batch that ends its transaction (with `Commit` or `Rollback`), because references cannot outlive their transaction. In a batch that leaves the transaction open, references from all parts are tracked under the `Batch`'s `request` ID and released together by a single `Discard` for that ID.
- **Retrying a batch:** After a `Conflict`, a self-contained batch (`Begin` ... `Commit`) can be resent unchanged with a new `request` ID and a new, strictly higher `transaction` ID.

---

## 6. Commits and Failure Recovery

| Response / Error Code | Outcome | Retry? |
| --- | --- | --- |
| `Committed` | Transaction is durably stored and visible to all clients. | — |
| `Conflict` (`400`) | A concurrent commit modified data this transaction relied on. Nothing was committed. | **Yes** |
| `Expired` (`406`) | The transaction or an upload it stored wrote blocks older than the uncommitted-data protection window (**24 hours** by default). Nothing was committed. | **Yes** |
| `Reclaimed` (`341`) | The database version this transaction was reading has been dropped. Nothing was committed. | **Yes** |
| `UniqueViolation` (`401`) | A concurrent commit inserted a conflicting unique key. Nothing was committed. | No |
| `CommitRefused` (`402`), `CommitFailed` (`404`) | Nothing was committed, and re-running the same transaction would fail identically. | No |
| `Unavailable` (`600`) | Underlying storage was temporarily unreachable. Nothing was committed. | **Yes** |
| `StatementFailed` (`405`) | `Commit` had `unless_failed = 1` and an earlier statement had failed; all changes were rolled back. | No |
| `InDoubt` (`403`) | **Commit outcome is unknown — it may or may not have succeeded.** | **No — send `Resume`** |

- **Transaction termination:** Every response to `Commit` (success or failure) ends the transaction.
- **Client-side retries:** The server never automatically retries transactions, because only the client knows what application logic ran between statements. Client libraries may offer a retry loop keyed on the `retry` flag (`0x02`).
- **Resolving `InDoubt` with `Resume`:** Send `Resume` carrying the in-doubt transaction's ID to poll for its final outcome, repeating until a definitive result is returned. If `Resume` itself fails with `TooManyRequests` (`506`), send `Resume` again (do **not** re-run the transaction). The server retains in-doubt commit state for the lifetime of the connection.
- **Connection lost during `Commit`:** If the connection drops while a `Commit` is in flight, the outcome cannot be queried over a new connection. For idempotency, write a marker row with a client-generated unique ID inside the transaction, reconnect, and query for that ID before deciding whether to retry.
- **Pipelining safety:** Pipelining writes followed by `Commit` (e.g., `INSERT`, `INSERT`, `Commit`) without waiting can commit partial work if an earlier statement fails, because statement errors do not abort the transaction. Prevent partial commits by setting `unless_failed = 1` on `Commit`, or by sending the operations as a `Batch`.

---

## 7. Large Values

`BLOB` values may exceed the memory capacity of both client and server. The protocol supports streaming uploads and random-access reads.

### Uploading

```text
Client                                        Server
------                                        ------
Upload  (req=7, tx=0, "shop")         -->     (no transaction needed)
Data    (req=7, tx=0, 1 MiB)          -->     (streamed directly to storage)
                                      <--     More     (req=7, tx=0, taken=1 MiB)
Data    (req=7, tx=0, ...)            -->
Finish  (req=7, tx=0)                 -->
                                      <--     Uploaded (req=7, tx=0, length=4 GiB)

Begin   (req=8, tx=3, "shop")         -->
Execute (req=9, tx=3, INSERT ...)     -->     params: ["a.iso", Upload(7)]
Commit  (req=10, tx=3)                -->     (zero-copy reference into storage)
```

- **Request ID lifecycle:** `Data` and `Finish` frames carry the parent `Upload`'s `request` ID (with `transaction = 0`). That `request` ID remains reserved for the upload until the connection closes or the client releases it with `Discard` (`transaction = 0`, `of = <upload request ID>`). Sending `Discard` while an upload is still in progress cancels it.
- **Failed uploads:** If the server responds to `Upload` with `Error`, any already-sent `Data` or `Finish` frames for that upload are ignored and the `request` ID becomes free for reuse.
- **Flow control:** The server advertises an `ahead` window in `Welcome` (default 1 MiB). At any time, total bytes sent across `Data` frames must not exceed `taken + ahead`, where `taken` starts at `0` and updates with each `More` response. Exceeding this window closes the connection with `TooFarAhead` (`511`).
- **Using uploads in SQL:** A completed upload can be passed as an `Upload` parameter (tag `7`) to any transaction on the same database, and may be reused multiple times (for example, when retrying a transaction after `Conflict` without re-uploading the bytes). Uploads are accepted only as whole column values in an `INSERT ... VALUES` or `UPDATE ... SET` targeting a non-indexed `BLOB` column. Using an upload anywhere else fails with `Invalid` (`302`) or `BadUpload` (`338`), because it would require loading the value into memory.
- **Age limit:** An upload remains valid for at least **24 hours** after it begins (by default). After that, any statement that attempts to store it fails with `UploadExpired` (`340`) without the `retry` flag (since reusing the same upload will always fail); `Discard` it and upload the bytes again. If the upload expires between the statement and `Commit`, the commit fails with `Expired` (`406`), and retrying the transaction with the same upload will then receive `UploadExpired`.
- **Limits and timeouts:** Up to **4** uploads (the `uploads` limit in `Welcome`) may be active concurrently on a single connection. Each also counts as an open transaction toward `server_transactions` while it runs. An upload that receives no data for **5 minutes** (`idle_transaction`) is aborted by the server.
- **Large upload commit impact:** Uploads have no hard size limit by default (`upload = u64::MAX` in `Welcome`). However, committing a transaction that stores a large upload blocks concurrent commits on that database during merge (roughly 5 seconds for 16 GiB on a small server), and merges time out after 30 seconds. Beyond roughly 60 GiB, a commit that contends with another commit may remain `InDoubt` regardless of how many times it is resumed.

### Reading

- When `Execute` is sent with `references = 1`, single-table queries return a `Reference` value (tag `8`, containing `id` and `length`) instead of inline bytes for any large `BLOB` column (values over 255 bytes, or values originally stored via `Upload`) projected directly as a result column.
- While the transaction remains open, send `Read(id, offset, length)` to fetch any byte range (up to the maximum frame size per `Read`).
- When `references = 0`, or when the query involves a join, subquery, compound query (`UNION`, etc.), or processes the column in any expression (`WHERE`, `ORDER BY`, `GROUP BY`, `DISTINCT`, or a function call), the server loads the value into memory: values up to **64 MiB** are returned inline, and larger values fail with `ResultTooLong` (`503`).
- **Row modification:** A reference reads the row as it existed when the query ran. If the transaction subsequently updates or deletes that row, reading the reference fails with `NoSuch` (`105`).

---

## 8. Error Codes

### 1xx — Connection and Protocol

| Code | Name | Description |
| --- | --- | --- |
| 100 | `Malformed` | Invalid, truncated, oversized, or trailing-byte frame, or invalid field encoding. **Closes the connection.** |
| 101 | `Version` | Unsupported protocol version in `Hello`. **Closes the connection.** |
| 102 | `Unexpected` | Message sent in the wrong connection state (e.g., a query before `Login`, or `Hello`/`Login` after authentication). **Closes the connection.** |
| 103 | `Number` | Invalid `request` ID (`0`, already in-flight, or reserved by an upload) or non-increasing `transaction` ID on `Begin`. **Closes the connection.** |
| 104 | `NoTransaction` | Referenced `transaction` ID is not currently open. |
| 105 | `NoSuch` | Referenced result set, upload, BLOB reference, or in-doubt commit does not exist (or is no longer valid). |

### 2xx — Access and Administration

| Code | Name | Description |
| --- | --- | --- |
| 200 | `LoginFailed` | Authentication failed. |
| 201 | `NotAllowed` | Profile lacks permission for the operation, or has been disabled or removed. |
| 202 | `NoDatabase` | Target database does not exist. |
| 203 | `DatabaseExists` | `CreateDatabase` name is already occupied by a non-database partition. |
| 204 | `NoProfile` | Referenced profile does not exist. |
| 205 | `BadName` | Invalid database name, profile name, or password. |
| 206 | `LastAdministrator` | `PutProfile` or `DropProfile` would leave no enabled administrator. Nothing was changed. |
| 207 | `WindowTooShort` | `Retention` requested a version window shorter than the uncommitted-data protection window. Nothing was changed. |
| 208 | `SnapshotsTooClose` | `Retention` requested a snapshot interval shorter than one hour. Nothing was changed. |

### 3xx — SQL Statements and Constraints

| Code | Name | Description |
| --- | --- | --- |
| 300 | `Parse` | SQL syntax error. |
| 301 | `Unsupported` | Syntactically valid SQL that is not supported by the server. |
| 302 | `Invalid` | Semantically invalid statement or request (e.g., contradictory clauses, disallowed operation, or misplaced part in a `Batch`). |
| 303 | `Type` | Type mismatch in an expression; `details["found"]` lists the types encountered. |
| 304 | `Evaluation` | Runtime evaluation error (e.g., division by zero). |
| 310 | `NoTable` | Referenced table does not exist. |
| 311 | `TableExists` | Table already exists. |
| 312 | `NoIndex` | Referenced index does not exist. |
| 313 | `IndexExists` | Index already exists. |
| 314 | `NoColumn` | Referenced column does not exist. |
| 315 | `DuplicateColumn` | Duplicate column name in a definition or list. |
| 316 | `NoCollation` | Referenced collation does not exist. |
| 317 | `NoSchema` | Referenced schema does not exist. |
| 318 | `NoFunction` | Referenced function does not exist. |
| 319 | `Ambiguous` | Unqualified identifier matches multiple targets. |
| 320 | `NoValue` | Parameter placeholder has no bound value. |
| 321 | `UnusedValue` | Supplied parameter value is not referenced by any placeholder in the statement. |
| 330 | `NotNull` | Attempted to write `NULL` into a `NOT NULL` column. |
| 331 | `Duplicate` | Write conflicts with a unique key held by an existing row. |
| 332 | `DuplicateRows` | Two rows written by the same statement collide on a unique key. |
| 333 | `RowTooLong` | Encoded row exceeds the maximum row size. |
| 334 | `BuildWithRows` | Attempted to write rows to a table on which the same transaction built an index. |
| 335 | `LastVersion` | Row has reached its maximum version limit. |
| 336 | `LeaseInDoubt` | Server could not confirm a row-ID lease. The transaction remains open and the statement can be retried. |
| 337 | `BadDefinition` | Invalid table or index definition. |
| 338 | `BadUpload` | Upload parameter used where streaming storage is not allowed. |
| 339 | `ValueTooLong` | Indexed value exceeds the maximum allowed size (64 MiB). |
| 340 | `UploadExpired` | Upload has aged past the protection window and can no longer be stored (Section 7). The transaction remains open; re-upload the bytes. |
| 341 | `Reclaimed` | Database version read by this transaction has been reclaimed under the retention policy. Roll back and retry from `Begin`. |

### 4xx — Commits (see Section 6)

| Code | Name | Description |
| --- | --- | --- |
| 400 | `Conflict` | Concurrent commit modified data this transaction depended on. |
| 401 | `UniqueViolation` | Concurrent commit inserted a conflicting unique key. |
| 402 | `CommitRefused` | Commit was permanently rejected. |
| 403 | `InDoubt` | Commit outcome is unknown; poll with `Resume`. |
| 404 | `CommitFailed` | Commit failed permanently. |
| 405 | `StatementFailed` | `Commit` had `unless_failed = 1` and an earlier statement had failed; rolled back. |
| 406 | `Expired` | Transaction or an adopted upload wrote blocks older than the uncommitted-data protection window. |

### 5xx — Limits and Lifecycle

| Code | Name | Description |
| --- | --- | --- |
| 500 | `Cancelled` | Request stopped by `Cancel`. |
| 501 | `TimedOut` | Statement exceeded its `timeout_ms` limit. |
| 502 | `TooMuchMemory` | Statement's working row set exceeded the server's per-statement memory limit. |
| 503 | `ResultTooLong` | Result set, buffered unfetched results, or inline large value exceeded the size limit. |
| 504 | `Closing` | Server is shutting down. |
| 505 | `TooManyTransactions` | Per-connection (`transactions` in `Welcome`) or server-wide (`server_transactions`) open transaction limit reached. |
| 506 | `TooManyRequests` | Too many requests queued for the transaction (count or byte limit), or too many concurrent non-transactional tasks. |
| 507 | `TooManyConnections` | Server-wide connection limit reached. |
| 508 | `Idle` | Login, transaction, or connection idle timeout expired. |
| 509 | `TooManyUploads` | Concurrent upload limit for the connection (`uploads` in `Welcome`) reached. |
| 510 | `UploadTooLong` | Upload exceeded the server's configured size limit. |
| 511 | `TooFarAhead` | Client sent upload `Data` bytes past the `ahead` flow-control window. **Closes the connection.** |

### 6xx — Server Errors

| Code | Name | Description |
| --- | --- | --- |
| 600 | `Unavailable` | Underlying storage system did not respond. |
| 601 | `Internal` | Unexpected internal server error. |

### Effect of Interrupted Statements (`500`–`503`)

- **Interrupted queries** (`500`–`503`) leave the transaction open and unchanged.
- **Interrupted writes** (a write statement stopped or failing mid-execution) terminate the transaction immediately: the error carries the `ended` flag (`0x01`), and any requests already queued behind it for that transaction are rejected with `NoTransaction` (`104`).
