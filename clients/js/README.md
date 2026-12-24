# magoidb

A Node.js client for `magoidb-server` with TypeScript types, connection pooling, row streaming, and large binary transfers. Zero runtime dependencies.

Requires **Node.js 22+**.

## Quick Start

```js
import { connect, real } from 'magoidb';

const conn = await connect({
  host: 'localhost',
  profile: 'ann',
  password: process.env.DB_PASSWORD,
});

await conn.transaction('shop', async (tx) => {
  await tx.execute('UPDATE stock SET n = n - 1 WHERE id = ?', [7]);
  await tx.execute(
    'INSERT INTO orders (id, item, total) VALUES (?, ?, ?)',
    [90, 7, real(2.5)],
  );
});

const { rows } = await conn.run('shop', 'SELECT id, n, price FROM stock WHERE id = ?', [7]);
console.log(rows); // [ [ 7, 9, 2.5 ] ]

await conn.close();
```

For web servers and concurrent workloads, use [`createPool`](#connection-pool) from `magoidb/pool` instead of managing single connections directly.

## Setup

`magoidb` is an ESM package (`"type": "module"`) in `clients/js/` with bundled TypeScript declarations and two entry points:

- `magoidb` — single connections, transactions, streaming, batches, large values, and admin calls.
- `magoidb/pool` — connection pooling.

Build the package from `clients/js/`:

```sh
npm install
npm run build
```

## Connecting

Use `connect(options)` to open a connection:

| Option | Default | Description |
| --- | --- | --- |
| `host` | `'127.0.0.1'` | Server hostname or IP address. |
| `port` | `5480` | Server port. |
| `profile` | *(required)* | Profile (username) to authenticate as. |
| `password` | *(required)* | Profile password. |
| `tls` | `false` on localhost | Node.js TLS options, or `false` to disable TLS on loopback hosts. |
| `name` | `'magoidb'` | Client name reported to the server. |
| `integers` | `'number'` | How `INTEGER` values are returned: `'number'` or `'bigint'`. |
| `connectTimeout` | `10000` | Timeout in milliseconds for connecting and authenticating. |

### TLS

Connections to non-localhost addresses require TLS. Pass any standard Node.js [`tls.connect()`](https://nodejs.org/api/tls.html#tlsconnectoptions-callback) options via `tls` (for example, a custom CA certificate or client cert):

```js
import { readFileSync } from 'node:fs';
import { connect } from 'magoidb';

const conn = await connect({
  host: 'localhost',
  profile: 'ann',
  password: process.env.DB_PASSWORD,
  tls: { ca: readFileSync('ca.pem') },
});

const rtt = await conn.ping();
console.log(rtt >= 0); // true

await conn.close();
```

See [docs/operators/sql-server.md](../../docs/operators/sql-server.md) (section 3) for configuring TLS certificates on `magoidb-server`.

### Connection Lifecycle

- **Reuse connections**: a single connection runs multiple concurrent transactions, so keep one open or use a pool rather than connecting per query.
- **`conn.ping()`**: checks connectivity and returns round-trip latency in milliseconds.
- **`conn.close({ signal? })`**: gracefully closes the connection, rolling back open uncommitted transactions and waiting for in-flight work to finish (aborting `signal` ends the wait immediately).
- **`conn.destroy()`**: closes the socket immediately without waiting.
- **`conn.closed`**: a promise that resolves when the connection closes (`undefined` for a normal close, or an `Error` if the connection dropped).

## Running Queries

For one-off statements, `conn.run()` runs a single SQL statement in its own transaction:

```js
import { connect } from 'magoidb';

const conn = await connect({
  host: 'localhost',
  profile: 'ann',
  password: process.env.DB_PASSWORD,
});

// Positional parameters (? or ?1, ?2, ...)
const { rows } = await conn.run(
  'shop',
  'SELECT id, n FROM stock WHERE n > ? ORDER BY id',
  [0],
  { rowMode: 'object', timeout: 5_000 },
);
console.log(rows[0]); // { id: 7, n: 9 }

// Named parameters (:name, @name, or $name; prefix is optional in keys)
const { changed } = await conn.run(
  'shop',
  'UPDATE stock SET n = n + :delta WHERE id = :id',
  { id: 7, delta: 1 },
);
console.log(changed); // 1

await conn.close();
```

Every query result includes:

- `rows`: an array of row arrays by default, or plain objects keyed by column name with `{ rowMode: 'object' }` (requires unique column names).
- `columns`: array of `{ name, type }` metadata (`type` is `'INTEGER'`, `'REAL'`, `'TEXT'`, `'BLOB'`, `'BOOLEAN'`, or `null`).
- `changed`: number of rows modified by a write statement.

You can pass `{ timeout }` (in milliseconds) or an `AbortSignal` (`{ signal }`) on statement options to limit execution time or cancel a running statement. Passing an already-aborted signal rejects immediately with a `Cancelled` error without sending the statement.

## Data Types

| SQL Type | Returned as | Accepted as parameter |
| --- | --- | --- |
| `NULL` | `null` | `null` (`undefined` is rejected) |
| `INTEGER` | `number` (or `bigint` with `integers: 'bigint'`) | `bigint`, safe integer `number`, `integer(x)` |
| `REAL` | `number` | non-integer `number`, `real(x)` |
| `TEXT` | `string` | `string` |
| `BLOB` | `Buffer` | `Uint8Array` (including `Buffer`) |
| `BOOLEAN` | `boolean` | `boolean` |
| Large `BLOB` | `Reference` (with `references: true`) | `Upload` |

### Strict Numeric Types

`magoidb-server` is strictly typed and does not implicitly convert between `INTEGER` and `REAL`. Whole JavaScript numbers are sent as `INTEGER` and fractional numbers (plus `NaN` and `±Infinity`) as `REAL`.

When passing a whole number to a `REAL` column, wrap it with `real(x)`. Use `integer(x)` if you want to be explicit about an integer.

### 64-Bit Integers

JavaScript `number` loses precision above `Number.MAX_SAFE_INTEGER` (2^53 − 1):

- **Writing**: pass a `bigint` for integers outside the safe range (unsafe integer `number` values throw `RangeError`).
- **Reading**: by default, reading an `INTEGER` outside the safe range throws `IntegerRangeError`. Set `integers: 'bigint'` on `connect()`, `createPool()`, or an individual query to receive all `INTEGER` values as `bigint`.

```js
import { connect, integer, real } from 'magoidb';

const conn = await connect({
  host: 'localhost',
  profile: 'ann',
  password: process.env.DB_PASSWORD,
});

await conn.transaction('shop', async (tx) => {
  // price is REAL: wrap whole numbers with real()
  await tx.execute('INSERT INTO stock (id, n, price) VALUES (?, ?, ?)', [8, 0, real(3)]);
  await tx.execute(
    'INSERT INTO stock (id, n, price) VALUES (:id, :n, :price)',
    { id: 9, n: integer(4), price: 4.5 },
  );
  await tx.execute('UPDATE stock SET n = ? WHERE id = ?', [2n ** 60n, 9]);
});

const { rows } = await conn.run(
  'shop',
  'SELECT id, n FROM stock WHERE id = ?',
  [9],
  { integers: 'bigint' },
);
console.log(rows); // [ [ 9n, 1152921504606846976n ] ]

await conn.run('shop', 'DELETE FROM stock WHERE id = ?', [9]);
await conn.close();
```

## Transactions

### Managed Transactions (Recommended)

`conn.transaction(database, fn, options?)` begins a transaction, runs `fn(tx)`, commits when `fn` resolves, and rolls back if `fn` throws.

If a retryable error occurs (such as a serialization `Conflict`), the callback is automatically retried with backoff (up to `attempts`, default `10`). Because `fn` may run more than once, avoid external side effects inside it.

### Manual Transactions

For explicit control, use `conn.begin(database)` along with `tx.execute()`, `tx.commit()`, and `tx.rollback()`. Transactions also support `await using`, which rolls back automatically if the block exits before `commit()`.

```js
import { connect } from 'magoidb';

const conn = await connect({
  host: 'localhost',
  profile: 'ann',
  password: process.env.DB_PASSWORD,
});

const tx = conn.begin('shop');
try {
  const { changed } = await tx.execute('UPDATE stock SET n = n + 1 WHERE id = ?', [7]);
  const { index } = await tx.commit();
  console.log(changed, typeof index); // 1 bigint
} catch (err) {
  await tx.rollback();
  throw err;
}

// Auto-rollback on scope exit with `await using` (Node 24+, or transpiled via TypeScript)
{
  await using scoped = conn.begin('shop');
  await scoped.execute('DELETE FROM stock');
} // rolled back here

const { rows } = await conn.run('shop', 'SELECT count(*) FROM stock');
console.log(rows); // [ [ 2 ] ]

await conn.close();
```

A failed statement inside a manual transaction rejects its promise without ending the transaction unless `err.ended` is `true` (for example, a cancelled write or an idle timeout).

### Handling `CommitUnknownError`

If the connection drops while a commit is in flight (or `commit({ signal })` is aborted), `commit()` throws `CommitUnknownError`. The transaction may or may not have committed, so never retry it blindly—instead, write a client-generated idempotency ID in the same transaction and check for it after reconnecting:

```js
import { randomUUID } from 'node:crypto';
import { CommitUnknownError, connect } from 'magoidb';

const options = {
  host: 'localhost',
  profile: 'ann',
  password: process.env.DB_PASSWORD,
};
const conn = await connect(options);

const transferId = randomUUID();
try {
  await conn.transaction('shop', (tx) =>
    tx.batch([
      { sql: 'UPDATE accounts SET balance = balance - ? WHERE id = ?', params: [10, 1] },
      { sql: 'UPDATE accounts SET balance = balance + ? WHERE id = ?', params: [10, 2] },
      { sql: 'INSERT INTO transfers (id) VALUES (?)', params: [transferId] },
    ]),
  );
} catch (err) {
  if (!(err instanceof CommitUnknownError)) throw err;
  const retryConn = await connect(options);
  const { rows } = await retryConn.run('shop', 'SELECT count(*) FROM transfers WHERE id = ?', [transferId]);
  console.log(rows[0][0] === 1 ? 'committed' : 'not committed');
  await retryConn.close();
}

await conn.close();
```

## Streaming Rows

For large result sets, use `tx.query()` instead of `tx.execute()`. It returns an `AsyncIterable` that streams rows incrementally with backpressure (default window size: 1 MiB, configurable with `{ window }`).

```js
import { connect } from 'magoidb';

const conn = await connect({
  host: 'localhost',
  profile: 'ann',
  password: process.env.DB_PASSWORD,
});

const ids = [];
await conn.transaction('shop', async (tx) => {
  const query = tx.query('SELECT id, n FROM stock ORDER BY id', [], { window: 64 * 1024 });
  for await (const [id] of query) {
    ids.push(id);
  }
});
console.log(ids); // [ 7, 8 ]

await conn.close();
```

Breaking out of the `for await` loop early automatically releases server resources. The returned `Query` object also provides `query.columns` (a promise), `query.changed` (set after completion), `query.cancel()`, and `query.discard()`.

## Batches

Use `conn.batch()` or `tx.batch()` to send multiple statements in a single round trip:

- **`conn.batch(database, statements, options?)`**: runs all statements in a new transaction, commits automatically, and retries retryable errors.
- **`tx.batch(statements, { commit?, ... })`**: runs statements in an existing transaction (pass `commit: true` to commit at the end).

Execution stops at the first failing statement and throws `BatchError`, which exposes `err.part` (0-based index of the failing step—in `conn.batch()` and `conn.run()`, index `0` is the implicit transaction start, so statements begin at `1`) and `err.results` (results of earlier statements). Inside `tx.batch()`, a failed statement leaves the transaction open so you can recover or roll back.

You can pass `{ signal }` to cancel a batch: any running statement fails with `Cancelled` (though a commit already in progress will finish), and `conn.batch()` rolls back without retrying.

```js
import { BatchError, connect } from 'magoidb';

const conn = await connect({
  host: 'localhost',
  profile: 'ann',
  password: process.env.DB_PASSWORD,
});

// Standalone batch: begins, executes, and commits in one round trip
const results = await conn.batch('shop', [
  { sql: 'UPDATE stock SET n = n - 1 WHERE id = ?', params: [7] },
  { sql: 'SELECT n FROM stock WHERE id = ?', params: [7] },
]);
console.log(results[1].rows, typeof results.index); // [ [ 10 ] ] bigint

// Batch inside an open transaction
const tx = conn.begin('shop');
try {
  await tx.batch([
    { sql: 'UPDATE stock SET n = 0 WHERE id = ?', params: [8] },
    { sql: 'INSERT INTO stock (id, n, price) VALUES (?, ?, ?)', params: [7, 0, 1.5] }, // duplicate id
  ]);
} catch (err) {
  if (!(err instanceof BatchError)) throw err;
  console.log(err.code, err.part, err.results.length); // Duplicate 1 1
}
await tx.batch([{ sql: 'UPDATE stock SET n = 1 WHERE id = ?', params: [8] }], { commit: true });

await conn.close();
```

## Connection Pool

Import `createPool` from `magoidb/pool` to manage a pool of connections for a server and profile. The pool shares connections across concurrent transactions, keeps idle connections alive, reconnects after failures, and retries lost transactions on another healthy connection (unless a commit is already in doubt).

```js
import { createPool } from 'magoidb/pool';

const pool = createPool({
  host: 'localhost',
  profile: 'ann',
  password: process.env.DB_PASSWORD,
  min: 1,
  max: 4,
});

pool.on('error', (err) => console.error('Pool connection error:', err.message));

const total = await pool.transaction('shop', async (tx) => {
  const { rows } = await tx.execute('SELECT sum(n) FROM stock');
  return rows[0][0];
});
console.log(total); // 11

await pool.run('shop', 'DELETE FROM carts WHERE id = ?', [5]);

console.log(pool.stats().open >= 1); // true
await pool.end();
```

`createPool()` accepts all [`connect()` options](#connecting) plus:

| Option | Default | Description |
| --- | --- | --- |
| `min` | `1` | Minimum connections kept open. |
| `max` | `4` | Maximum connections opened by the pool. |
| `perConnection` | `8` | Concurrent transactions on a connection before opening another. |
| `transactions` | `32` | Maximum concurrent transactions across the pool. Lowered to the server's own limit if that is less. |
| `waitFor` | `30000` | Max milliseconds to wait for capacity before throwing `PoolTimeoutError`. |
| `idle` | `60000` | Milliseconds before closing an idle connection above `min`. |
| `maxLifetime` | *(none)* | Optional max age in milliseconds before retiring a connection. |
| `pingAfter` | `240000` | Milliseconds of inactivity before pinging an open connection. Lowered if the server closes idle connections sooner than its default. |

Pool methods mirror `Connection`: `pool.run()`, `pool.transaction()`, `pool.batch()`, `pool.begin()`, `pool.upload()`, plus `pool.withConnection(fn)` (borrows a connection for the duration of `fn`), `pool.stats()`, and `pool.end({ timeout? })` (graceful shutdown, default `10000` ms).

## Large Binary Values

For `BLOB` values too large to hold in memory at once, stream them in with `upload()` and stream them back with `{ references: true }`.

- **Uploading**: `conn.upload(database, source, { signal?, attempts? })` accepts a `Uint8Array`, `Blob`, Node `Readable`, or any iterable/async iterable of `Uint8Array`. Pass the returned `Upload` as a parameter in `VALUES` or `SET` on the same connection and database. Always call `upload.discard()` (or use `await using`) when finished.
  - Store an upload within 24 hours of starting it. After that window, any statement referencing the upload fails with `UploadExpired` (which is not retried); start a new upload with `upload()`.
  - With a pool, use `pool.upload()` and pin the transaction to that upload's connection: `pool.transaction(db, fn, { on: upload })`. Pinned transactions are never retried on a different connection and fail immediately with `ConnectionError` if that connection is closed or not managed by the pool.
- **Downloading**: pass `{ references: true }` to `tx.execute()` or `tx.query()` to receive `Reference` handles instead of `Buffer`s for large `BLOB` columns. Read slices with `ref.read(offset, length)` or stream with `ref.stream({ start?, end? })` while the transaction is open, then call `result.discard()` (or use `await using`).

```js
import { Readable } from 'node:stream';
import { connect } from 'magoidb';

const conn = await connect({
  host: 'localhost',
  profile: 'ann',
  password: process.env.DB_PASSWORD,
});

// Stream an 8 MiB value into the database
const source = Readable.from((function* () {
  for (let i = 0; i < 8; i++) yield Buffer.alloc(1024 * 1024, i);
})());
const upload = await conn.upload('shop', source);
try {
  await conn.transaction('shop', (tx) =>
    tx.execute('INSERT INTO files (name, data) VALUES (?, ?)', ['a.bin', upload]),
  );
} finally {
  await upload.discard();
}

// Read it back lazily via a Reference
await conn.transaction('shop', async (tx) => {
  const result = await tx.execute(
    'SELECT data FROM files WHERE name = ?',
    ['a.bin'],
    { references: true },
  );
  try {
    const ref = result.rows[0][0];
    console.log(ref.length); // 8388608
    console.log((await ref.read(1024 * 1024, 4)).toString('hex')); // 01010101

    let total = 0;
    for await (const chunk of ref.stream()) {
      total += chunk.length;
    }
    console.log(total); // 8388608
  } finally {
    await result.discard();
  }
});

await conn.close();
```

## Error Handling

| Error Class | When it is thrown | Notable properties |
| --- | --- | --- |
| `DbError` | Server rejected a query, ended a transaction, or refused login | `code`, `number`, `retry`, `ended`, `details`, `statement`, `span` |
| `BatchError` | A statement inside a batch failed (extends `DbError`) | `part`, `results` |
| `CommitUnknownError` | Connection dropped or aborted while committing | `cause` |
| `ConnectionError` | Socket, TLS, timeout, or pool shutdown failure | `cause`, `failure` |
| `IntegerRangeError` | An `INTEGER` result exceeded `Number.MAX_SAFE_INTEGER` | `column`, `row`, `value` |
| `PoolTimeoutError` | Pool did not have capacity within `waitFor` ms | — |
| `ProtocolError` | Unexpected or invalid response from server | — |

```js
import { DbError, codes, connect } from 'magoidb';

const conn = await connect({
  host: 'localhost',
  profile: 'ann',
  password: process.env.DB_PASSWORD,
});

try {
  await conn.run('shop', "SELECT 'été' AS label, prix FROM stock");
} catch (err) {
  if (!(err instanceof DbError)) throw err;
  console.log(err.code, err.number === codes.NoColumn); // NoColumn true
  console.log(err.statement.slice(...err.span)); // prix
}

await conn.close();
```

`codes` maps error names (such as `codes.Conflict`, `codes.Duplicate`, `codes.NoColumn`) to numeric error codes. When `err.span` is present, `err.statement.slice(...err.span)` extracts the failing part of the SQL string.

## Admin API

Profiles with administrator privileges can manage databases, profiles, and version retention via `conn.admin` (non-admin profiles receive a `NotAllowed` error):

```js
import { connect } from 'magoidb';

const conn = await connect({
  host: 'localhost',
  profile: 'ann',
  password: process.env.DB_PASSWORD,
});

await conn.admin.createDatabase('archive');
await conn.admin.putProfile('bob', { password: 'secret', admin: false, enabled: true });
await conn.admin.putProfile('bob', { enabled: false }); // omits password to keep existing one
const profiles = await conn.admin.listProfiles();
console.log(profiles.some((p) => p.name === 'bob' && !p.enabled)); // true
await conn.admin.dropProfile('bob');

const { databases } = await conn.admin.space();
console.log(databases.map((db) => `${db.name}: ${db.live} bytes`));
const day = 24 * 3600 * 1000;
const snapshots = { every: day, keep: 180 * day, atLeast: 10 };
const change = { database: 'archive', versions: 90 * day, atLeast: 50, snapshots };
const preview = await conn.admin.retention(change); // changes nothing
console.log(`would drop ${preview.databases[0].dropped} old versions`);
await conn.admin.setRetention(change);
// await conn.admin.stop(); // shuts down the server

await conn.close();
```

`putProfile` sets both flags each time: `admin` defaults to `false` and `enabled` to `true`. To change an administrator's password, pass `admin: true` as well.

The server always keeps one enabled administrator. Dropping, disabling, or demoting the last one fails with a `LastAdministrator` error and changes nothing.

### Retention and Space Reclamation

By default, every database keeps its full commit history indefinitely. Space used by historical versions is only reclaimed once a retention policy drops them.

- `setRetention({ database, versions, atLeast, snapshots })` sets the retention policy: `versions` is a duration in milliseconds or `'forever'`, and `atLeast` is the minimum number of versions kept regardless of age. Omitted fields keep their current settings. Omitting `database` applies the change to all existing databases and sets the default for future databases.
- `snapshots: { every, keep, atLeast }` retains periodic snapshots beyond the `versions` window. Each snapshot is the latest version at an aligned UTC interval (for example, `every: 24 * 3600 * 1000` selects the version at each UTC midnight). Snapshots are kept for `keep` milliseconds (or `'forever'`), keeping at least `atLeast` snapshots regardless of age. Pass `snapshots: null` to disable and drop all snapshots. Intervals shorter than one hour fail with `SnapshotsTooClose`.
- `retention(change)` previews the effect of a change without modifying anything, reporting how many versions would be kept and dropped in each database. Called with no arguments, it returns the current policies.
- `since` is the commit timestamp of the oldest retained version, or `null` if no versions have ever been dropped for that database.
- `keptSnapshots` reports the `count` of retained snapshots before `since`, along with the commit timestamp (`since`) of the oldest snapshot.
- Dropped versions are deleted permanently; extending the retention window later does not restore them.
- The minimum retention window is 24 hours by default. Shorter windows fail with `WindowTooShort`.

If an open transaction's base version is dropped while it is running, subsequent operations fail with `Reclaimed`. This error sets `retry: true`, so `conn.transaction()` automatically retries it on a newer version.

Both `retention()` and `space()` include `_server`, the internal database that stores user profiles.

`space()` reports storage usage in bytes (for a single replica): `live` (current versions), `old` (historical versions only), `dead` (unreferenced space awaiting reclamation), and `givenBack` (space reclaimed so far). The server recalculates these figures periodically (hourly by default, and daily for `live`). If `stopped` is non-null on a group, an internal error has halted reclamation for that group and requires operator intervention.

## Limits

Default limits enforced by `magoidb-server` and `magoidb`. A server can be set up with others: `conn.limits` gives those of the server you are connected to, with sizes in bytes, times in milliseconds, and `Infinity` for no limit.

| Limit | Default | `conn.limits` | Notes |
| --- | --- | --- | --- |
| Open transactions per connection | `32` | `transactions` | Additional `begin()` calls queue until a slot frees up. |
| Open transactions per server | `64` | `serverTransactions` | Shared across all connected clients, and counts uploads in progress. |
| Concurrent requests per transaction | `64` | `requests` | Extra requests queue client-side until earlier ones finish. |
| Request data waiting per transaction | `64 MiB` | `requestBytes` | Extra requests queue client-side until earlier ones finish. |
| Concurrent uploads per connection | `4` | `uploads` | Additional uploads wait for an active upload to finish. |
| Upload size | *(none)* | `upload` | A longer upload is rejected with `RangeError`. |
| Statements per batch | `1,000` | — | Includes implicit begin/commit parts for `conn.batch()`. |
| Result data held per transaction | `64 MiB` | `results` | Use `tx.query()` to stream larger result sets. |
| Single message / inline value size | `64 MiB` | `frame` | Use `upload()` for larger binary values. |
| Idle transaction timeout | `5 min` | `idleTransaction` | The server automatically ends transactions with no activity. |
| Idle connection timeout | `10 min` | `idleConnection` | `createPool()` automatically pings idle connections every 4 minutes. A connection used without a pool needs its own `conn.ping()`. |

### Platform Notes

- Supports **Node.js 22+** only (not browsers, Deno, or Bun).
- Native `await using` syntax requires **Node.js 24+** (on Node 22, compile with TypeScript targeting ES2022 or earlier).

## Further Reading

- [SQL dialect reference](../../docs/client/sql.md)
- [Running and configuring `magoidb-server`](../../docs/operators/sql-server.md)
- [SQL wire protocol specification](../../docs/client-implementors/sql-protocol.md)
