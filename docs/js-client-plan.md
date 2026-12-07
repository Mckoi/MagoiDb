# A JavaScript library for the SQL server, with a pool: implementation plan

`dbserver` speaks a binary protocol of its own over TCP (`docs/client-implementors/sql-protocol.md`), and
the one client there is, `server/src/client.rs`, is Rust's and blocks. This plan adds a library for
Node.js applications: it connects, logs in, runs transactions and statements on one connection side by
side, commits with each outcome told apart, runs a transaction again where the server says it may succeed,
streams large values both ways, and has a pool that shares a few connections among many transactions.

```js
import { connect, real } from 'dbclient';
import { createPool } from 'dbclient/pool';

const conn = await connect({ host: 'db.example', profile: 'ann', password, tls: { ca } });
const tx = conn.begin('shop');                   // Begin sent; nothing waited for
await tx.execute('UPDATE stock SET n = n - 1 WHERE id = ?', [7]);
const { rows } = await tx.execute('SELECT n, price FROM stock WHERE id = ?', [7]);
await tx.commit();                               // resumed by itself if in doubt

const pool = createPool({ host: 'db.example', profile: 'ann', password, tls: { ca } });
await pool.transaction('shop', async (tx) => {   // run again on a conflict
  await tx.execute('INSERT INTO orders (id, item, total) VALUES (?, ?, ?)', [90, 7, real(20)]);
});
await pool.run('shop', 'DELETE FROM carts WHERE id = ?', [5]);   // one batch, one round trip
```

**Status:** written on 6 December 2026 against `2584772`, **built the same day, every step**: Node
installed on the laptop server with your word, the tests passing there on Node 22 and 24, and step 8's
gate decided by you after its measurements: **the pool's defaults kept as built**. You settled two points before it was written, marked **(decided)**, and confirmed its
twenty-four [assumptions](#assumptions) as written the same day, in one answer: a review's
recommendation of each with its reason. The review's findings against the server's code are folded
into the sections they touch. [Implementation notes](#implementation-notes) has each step's report,
where the code departs from the plan, the eighteen deliberate breaks and what was not checked.

In short:

1. **A package of its own**, `clients/js/`, named `dbclient`, written in TypeScript, with
   `typescript` and `@types/node` as its only development dependencies and **no runtime dependency**:
   Node's own `net`, `tls` and `node:test` **(decided)**.
2. **Node.js alone**, 22 and later **(decided)**. Deno, Bun and browsers are left for later.
3. **One connection carries many transactions.** Requests go out without waiting, as the protocol
   allows, and answers find their request by its number. A transaction's statements are sent behind
   its `Begin` at once.
4. **Values are strict both ways** (section 4): a JavaScript number has no type of its own, so the
   library says which it sends, and an INTEGER past 2^53 is never rounded.
5. **Commits are told apart** (section 7). A commit in doubt is resumed by the library; one whose
   connection is lost is an error of its own, never run again.
6. **A retry loop** runs a transaction again only where the server sets **retry**, and a batch that
   begins and commits its own transaction is sent again as it is.
7. **Rows can be streamed** with the protocol's windows, so a slow reader never stalls the socket the
   other transactions share.
8. **Large values** are uploaded from a stream with the server's credit kept exactly, and read back
   by reference as a stream.
9. **The pool shares connections** (section 12): a transaction goes on the connection with the
   fewest, up to a limit the server announces, and new connections are opened sparingly, since a login
   takes some 130 ms by design.
10. **Tested against the vectors first**, then against a scripted server for what a real one will not
    do on demand, then against `dbserver` itself, killed and restarted, and a soak through the pool with
    connections cut at random.

Twelve things are easy to miss:

- **A JavaScript number has no tag.** `1` sent as an INTEGER into a REAL column is refused (`Type`, "a
  value for a REAL column, found INTEGER", run), and `1.5` cannot be an INTEGER. Whichever tag a number
  takes by default, the other has to be said (`real(1)`, `integer(x)`).
- **An INTEGER is an `i64`**, and a number holds integers exactly only up to 2^53 - 1. Rounding one
  would change a key without a word.
- **A connection carries 32 transactions** (`Welcome`), the server 64 in all. A pool that gives each
  transaction a connection of its own, as most pools do, would log in once a transaction and waste
  what the protocol gives.
- **Logins are slow on purpose**: 600,000 rounds of PBKDF2, 4 at once on the server. One took 111 to
  259 ms on the development PC, and 8 at once 0.67 to 1.44 s in all (run). A pool that opens many
  connections at once delays itself and every other client's login.
- **A slow reader must not stall the socket.** The server ends a connection whose write has waited
  30 s, and with it every transaction on it. So a result read slowly is read by windows (`Fetch`), and
  the socket is never paused.
- **Past 64 requests waiting for one transaction** (or 64 MiB of them) the server refuses the next,
  `TooManyRequests`. 1,000 `INSERT`s sent at once were refused past the 64th, and the `Commit` after
  them too (run). The library holds the rest itself.
- **A number can be held long after its answer.** A paused result, the references a statement gave and
  an upload keep their request's number, and a request sent under it again lets go of them. The numbers
  wrap after 2^32, so the library skips every number still held.
- **An upload's credit is exact.** One byte past it closes the connection (`TooFarAhead`), and every
  transaction on it with it.
- **Ending the socket's sending half rolls everything back**, and a commit then is unknown. `close()`
  waits for the last answers first.
- **A span counts bytes of UTF-8**; a JavaScript string counts UTF-16 units. And `TextEncoder` turns a
  lone surrogate into U+FFFD without a word, so a string is checked before it is sent.
- **`Welcome` does not say everything a client must keep to**: not the 4 uploads at once, not the
  server's 64 transactions, not the idle limits. And the protocol document does not say that requests
  waiting are limited in bytes too, that a `Cancel`'s own number is passed over, or that a batch that
  ends its transaction refuses `references` (the server's code does each).
- **The laptop server, where measurements are taken, has no Node** (run). Step 8's gate is yours.

## 1. Terms

- **Connection**: one socket to a server, logged in as one profile.
- **Place**: a transaction open on a connection, of the 32 `Welcome` allows there. An upload takes one of
  the server's 64 too while it is being sent (`uploads.rs`).
- **Request**: a message that gets an answer, under a number of the connection's.
- **Held number**: a request's number the library may not use again yet: its answer is still to come,
  or a paused result, references or an upload are kept under it.
- **Retry**: the failure's flag 2, "the same transaction, run again from `Begin`, may succeed".

## 2. What exists

- `docs/client-implementors/sql-protocol.md`, which stands on its own, and `server/vectors/`, every
  message once as a line of prose and a line of hexadecimal. Seven of the client's, encoded by a spike
  with Node's built-ins, matched their vectors byte for byte (run).
- `server/src/client.rs`: a Rust client that blocks, and sends and waits apart. It is the model for the
  order of things (no password before `Welcome`; an upload's credit), not for the API.
- `dbserver DIR --listen 127.0.0.1:0` listens on a free port and prints it, `listening on
  127.0.0.1:57800` (run), which the tests read. `dbserver profile DIR NAME` makes the first
  administrator, its password on standard input; `server/tests/certs/` has a certificate for
  `localhost` and `127.0.0.1`, its authority `ca.pem`, and `other-ca.pem`, which signs nothing there.
- Node 24.15.0 and npm 11.12.1 on the development PC. None on the laptop server (run).
- The client guide (`docs/client/`) is for Rust application code; the library's guide is its own
  (section 15).

## 3. The package

```text
clients/js/
  package.json        "dbclient", "type": "module", "engines": node >= 22; two exports: "." and "./pool"
                      devDependencies: typescript, @types/node; no dependencies
  tsconfig.json       strict, ES2022, NodeNext modules, declarations emitted to dist/
  src/index.ts        the public names
  src/protocol/       no I/O: frames.ts (writing, and reading frames out of chunks), values.ts,
                      messages.ts (the client's encoded, the server's decoded), codes.ts
  src/connection.ts   the socket, Hello and Login, numbers, routing, queues, unasked messages, closing
  src/transaction.ts  statements, commit, rollback, resume
  src/result.ts       whole results and streamed rows: Fetch, Discard
  src/batch.ts        batches and run
  src/large.ts        uploads and references
  src/retry.ts        the loop and its waits
  src/errors.ts       the errors, spans
  src/admin.ts        the administrators' requests
  src/pool.ts         the pool: it names the public API of the rest alone
  test/               node:test files, the scripted server, the dbserver harness, the soak
  README.md           the guide for application code
```

- `npm run build` is `tsc`; `npm test` builds and runs `node --test` over `dist/test/`;
  `npm run test:unit` runs the tests that need no `dbserver`. No formatter or linter: the user allowed
  two development dependencies, and `tsc --strict` is the check (24).
- The protocol's code knows no socket, so the vectors' test and the scripted server use it as it is.
  What only a server sends is encoded by the tests' own code (`test/support/server-codec.ts`), not the
  library's.
- It is outside both cargo workspaces, and nothing of the root's or `server/`'s commands builds it.

## 4. Values

| SQL | Read as | Sent from |
| --- | --- | --- |
| NULL | `null` | `null`; `undefined` is refused |
| INTEGER | a `number`; past +/-(2^53 - 1), an error (4); every one a `bigint` with `integers: 'bigint'` | a `bigint`; a `number` that is an integer within +/-(2^53 - 1); `integer(x)` |
| REAL | a `number` | a `number` that is not an integer (`NaN` and the infinities among them); `real(x)` for any number |
| TEXT | a `string` | a `string` with no lone surrogate |
| BLOB | a `Uint8Array` (a `Buffer`) | a `Uint8Array`, a `Buffer` among them |
| BOOLEAN | `true`, `false` | `true`, `false` |
| a large BLOB, by reference | a `Reference` (section 9) | |
| an upload | | an `Upload` (section 9) |

- **A number is an INTEGER where `Number.isInteger` says so**, and a REAL where it does not (3). `-0` is
  the INTEGER 0, so `real(-0)` is how to send the REAL. An integral number past 2^53 - 1 is refused
  before anything is sent, `RangeError`, since it has already lost its last digits: a `bigint` or
  `real(x)` says which was meant. A `bigint` outside the `i64` is refused alike.
- **An INTEGER read past 2^53 - 1** fails its statement with `IntegerRangeError`, naming the column and
  the row (4), rather than giving a number off by some units. The transaction goes on: the library
  refuses the value, the server did not. `integers: 'bigint'` is set on a connection, a pool or one
  statement.
- **Text** is checked with `isWellFormed()` before it is encoded (21), and what the server sends is
  decoded with `fatal: true`: bytes that are not UTF-8 are a `ProtocolError`, which closes the connection.
- **Named parameters** are an object's keys, with their prefix as written in the statement (`':a'`); a key
  with no prefix is taken as `:key`. Numbered ones are an array, `?1` its first.
- **The protocol's own numbers**: a commit's log index is a `bigint`; rows changed, lengths and offsets
  are numbers, refused past 2^53 - 1 (8 PiB, never met). A reference's number stays inside its object.

## 5. A connection

```ts
connect(options): Promise<Connection>
  host = '127.0.0.1', port = 5480, profile, password,
  tls: tls.ConnectionOptions | false,   // false (no encryption) only for a loopback host
  name = 'dbclient', integers = 'number', connectTimeout = 10_000
```

1. **Connect**, and with `tls` make the handshake with `minVersion: 'TLSv1.3'`. Node's `tls` and the
   server's `rustls` agreed on TLS 1.3 with the tests' certificates (run). Without `tls` the host must be a
   loopback one, `localhost`, an address of `127.0.0.0/8` or `::1`, as the server's own rule has it (23).
2. **`Hello`, and wait for `Welcome`**, whose limits the connection keeps (`conn.limits`). The password
   goes out only after it. A `Goodbye` can come in its place: a plain listener with no room says
   `TooManyConnections`, or `Closing` once it stops, before it reads anything (`session.rs`, `refuse`; a
   TLS one only closes the socket). `connect` then fails, a `ConnectionError` holding its `DbError`.
3. **`Login`.** A `LoginFailed` fails `connect`; the library does not ask again. Before login a frame is
   at most 4 KiB, so a profile and password longer than that are refused before they are sent.

**Numbers.** A request's number comes from a counter that starts at 1, wraps past 2^32 - 1 to 1 and skips
every held number. The server passes over a `Cancel`'s own number (`session.rs`); the library sends 0,
as the vectors do. A transaction's number rises with
each `Begin`, a batch's own among them, and one refused still uses its number up; at 2^32 - 1 the
connection begins no more and is closed once its transactions end (a pool replaces it).

**Answers** go to their request by its number; the frames of one request (`Columns`, `Rows`..., `Done`)
until its last, which is the one that ends it (`Done`, `Paused`, `Ok`, `Began`, `Committed`, `Data`,
`Uploaded`, `Profiles`, `Error`), or for a batch the last of its parts'. Request 0 is the server's:

- **`Ended`** (a transaction number in the frame): the transaction is over. What still waits for it is
  answered `NoTransaction` by the server; the library rejects each with the `Ended` failure, which says
  why, the `NoTransaction` as its `cause`. A later call on it is refused at once.
- **`Goodbye`**: the server closes the connection, and its failure (`Idle`, `Closing`,
  `TooManyConnections`...) is the error of everything still waiting. A commit still waiting is
  `CommitUnknownError` (section 7).

**Sending.** Frames made in one turn of the event loop are written together (`cork`, then `uncork` on the
next tick). Past what `socket.write` takes, the library keeps them and writes on `drain`. **What it holds
back** rather than have the server refuse:

| Limit | From | Past it |
| --- | --- | --- |
| Requests waiting for one transaction | `Welcome`: 64 | held, sent as answers come |
| Their bytes | the longest frame, 64 MiB (`worker.rs`; not in the protocol document yet) | held alike |
| Transactions open on the connection | `Welcome`: 32 | a `Begin` held until a place is free |
| Uploads at once | 4 (the protocol document) | held until one ends |
| A frame | `Welcome`: 64 MiB | refused before it is sent: a large value goes as an upload |

**Reading.** Every chunk is taken at once and cut into frames; a length below 9 or past the longest frame
is a `ProtocolError`, and the buffer never grows before the length is looked at. The socket is never
paused: rows a caller has not taken yet are bounded by the windows the library asked for (section 6).

**Liveness.** TCP keep-alive is set with its first probe after 30 s (`setKeepAlive(true, 30_000)`: Node's
delay of 0 leaves it to the system, often 2 hours), so that a peer gone without a word is found. `conn.ping()` sends `Ping` and gives the round trip. A bare connection
sends nothing unasked, so after 10 minutes with no frame the server says `Goodbye` (`Idle`); a pool pings
the ones it keeps (section 12).

**Ending.** `close()` begins nothing more and rejects at once, with a `ConnectionError`, what the library
holds and has not sent: a `Begin` waiting for a place, requests past the limits above. Then it rolls back
every open transaction that has no `Commit` in flight, waits for every last answer, a commit in doubt
until it has an outcome (section 7), and only then ends the socket (18). A `signal` given to `close`
stops the wait, and the connection is then destroyed. `destroy()` ends it at once: the server rolls back
what was open, and a commit in flight is unknown.

## 6. Transactions and statements

```ts
const tx = conn.begin('shop', { signal });   // a Transaction at once; its Begin sent, or held for a place
await tx.began;                              // only to wait for Began
const r = await tx.execute(sql, params, { timeout: 5_000, signal, integers, rowMode, references });
for await (const row of tx.query(sql, params, { window: 1 << 20 })) { ... }
const rs = await tx.batch([{ sql, params }, ...], { commit: true });
const { index } = await tx.commit();         // or { ifNoneFailed: false }
await tx.rollback();
await using tx2 = conn.begin('shop');         // rolled back when the scope ends, if still open
```

- **`begin` returns at once** (6), and every request of the transaction is sent behind its `Begin` without
  waiting, since the server runs them in order. A `Begin` that fails fails each request behind it with its
  own failure. `await conn.begin(...)` works the same, since a transaction is no promise. `begin`'s
  `signal` stops only the wait for a place, while the `Begin` is held: once it is sent, ending the
  transaction is `rollback`'s.
- **No promise of the library's ends the process unobserved.** Node ends one on a rejection nobody
  handles, and `tx.began` and a stream's `columns` are made whether or not the caller ever looks. So each
  is made from the state already settled when it is first read, or has a handler of the library's
  attached; a failure nobody waits for there comes out of the statements that follow.
- **A refused statement does not end its transaction.** Its promise rejects, and the transaction goes on,
  unless the failure is **ended**: then the transaction is over, and what waited for it is rejected as
  `Ended` is.
- **`execute`** gives the whole result: `{ columns, rows, changed, discard() }`, `columns` each a name and
  a type (`'INTEGER'`, `'REAL'`, `'TEXT'`, `'BLOB'`, `'BOOLEAN'` or `null` for none). `discard()` (and
  `await using`) lets go of the references it gave (section 9), and does nothing for a result with none.
  It sends `window` 0, so the server sends every row, within the transaction's 64 MiB. Rows are arrays (5); `rowMode: 'object'` gives
  objects by column name, and refuses a result with two columns of one name before its first row.
- **`query`** streams: an async iterable of rows, with `columns` (a promise), `changed` once it ends,
  `cancel()` and `discard()`. It sends `Execute` with a window (1 MiB by default), and `Fetch` once the
  rows of a window are taken, so that at most two windows are held. Leaving the loop early sends `Discard`,
  and so does a row the library refuses (`IntegerRangeError`), which ends the stream with that error:
  the server lets go of the rows it held, and the number is free again.
  A caller that does not read holds up no other transaction: the server pauses, the socket does not.
- **Stopping**: `timeout` is the statement's `timeout_ms`, counted by the server from the statement's
  start. A `signal` that aborts sends `Cancel`, and the promise rejects when the server answers, with
  `Cancelled` and its flags (11), so the transaction's state is known: a query stopped leaves it as it was,
  a write stopped ends it. A `Cancel` that comes too late does nothing, and the answer stands.
- **`commit`** sends `Commit` with **"only if no statement failed"** set where any statement of the
  transaction had no answer yet (7): whoever waited for every answer has seen each failure, and may have
  meant to go past one; whoever did not, has not. `ifNoneFailed` sets it either way. Section 7 has what
  comes back.
- **`rollback`** of a transaction the server has ended resolves without sending anything.
- A transaction left open with no request for 5 minutes is ended by the server (`Ended`). The library adds
  no timer of its own.
- **`await using`**: transactions, results, streams and uploads have `[Symbol.asyncDispose]`, and
  `tsconfig.json`'s `lib` takes `ESNext.Disposable` for its type. The syntax is native on Node 24 (run);
  on Node 22 it needs a compiler that lowers it, TypeScript's among them (the review's; checked at step 3).

## 7. Commits, retries and doubt

| The server answers | `commit()` | Run again? |
| --- | --- | --- |
| `Committed` | resolves, `{ index }` | |
| `Conflict`, `Unavailable` | rejects, **retry** set | yes |
| `UniqueViolation`, `CommitRefused`, `CommitFailed`, `StatementFailed` | rejects | no |
| `InDoubt` | sends `Resume` until another answer, then as that one | |
| nothing: the connection was lost after the `Commit` went, or while a `Resume` waited | rejects, `CommitUnknownError` | **no** |

- **In doubt** (8): `Resume` goes under the transaction's number, again after a `TooManyRequests`, with a
  wait from 50 ms doubling to 2 s between. The server keeps the commit for as long as the connection lives;
  the connection is not closed by `close()` or a pool while one is in doubt. A `signal` given to `commit`
  stops the asking: it then rejects `CommitUnknownError`, and the commit stays in doubt at the server.
- **A batch that commits is the same** (`conn.batch`, `conn.run`, `tx.batch(..., { commit: true })`): where
  its `Commit` part is `InDoubt`, the server keeps the commit under the batch's transaction number (`worker.rs`,
  `settle`), and the library resumes it there; a connection lost while the batch or its `Resume` waits is
  `CommitUnknownError`. Left alone, it would stay in doubt with no handle for the caller to ask by.
- **`CommitUnknownError`** is the one outcome no loop runs again. Its message gives the protocol's remedy:
  write a row with an id of the client's own in the same transaction, and look for it after connecting
  again.

**The loop** (9):

```ts
await conn.transaction('shop', async (tx) => { ... }, { attempts: 10, signal });
```

- It begins, runs the function, and commits. **It runs again only where a failure has retry set**, from
  the `Begin` (`TooManyTransactions`), a statement or the commit, with a random wait from 2 ms growing to
  250 ms, as `Backoff` waits in the Rust guide, up to 10 attempts; then the last failure is thrown.
- The function's own error rolls back and is thrown, not run again. So is a failure with no retry.
- On a bare connection a lost connection ends the loop (`ConnectionError`). The pool's loop runs the
  transaction again on another connection where its `Commit` had not been sent, since the server rolled
  it back (section 12).
- The function runs again whole, so what it does outside the transaction is done again: the guide says so.

## 8. Batches

```ts
await conn.batch('shop', [{ sql, params }, ...]);   // its own Begin and Commit
await conn.run('shop', sql, params);                // a batch of one statement
await tx.batch([...], { commit: false });           // in a transaction open, which it may end
```

- One request, at most 1,000 parts, its answers sent once it has ended, its results whole. The library
  refuses before sending what the server would: more parts, a `window`, and `references` in a batch that
  ends its transaction (`worker.rs`).
- **It stops at the first part that fails**, and rejects with `BatchError`: the failure, the part it was
  (its `part` detail, counted from 0), and the results of the parts before it.
- **A batch of its own transaction** (`conn.batch`, `conn.run`) that fails and leaves the transaction
  open is rolled back by the library (10), since no caller holds it; and on **retry** it is sent again
  as it is under a new transaction number, safe since nothing runs between its parts, up to the loop's
  attempts. `conn.run` is the cheap way to a statement alone: one round trip, a conflict run again.
- **In a transaction open**, a failed part leaves it open with what the parts before it did: the caller
  goes on or rolls back.
- **Its `Commit` in doubt is resumed** as `commit()`'s is (section 7).
- **References of a batch that does not end its transaction** are held, every part's, under the batch's one
  request number (`worker.rs`: a statement's references go under its request's number). So the batch's
  results share one `discard()`, which lets go of all of them together, and the number stays held until it
  is called, or the transaction ends.

## 9. Large values

```ts
const upload = await conn.upload('shop', fs.createReadStream('a.iso'));   // { length }
await conn.transaction('shop', (tx) => tx.execute('INSERT INTO files VALUES (?, ?)', ['a.iso', upload]));
const { rows } = await tx.execute('SELECT data FROM files WHERE name = ?', ['a.iso'], { references: true });
rows[0][0].stream().pipe(fs.createWriteStream('copy.iso'));               // a Reference
```

**Storing.** `upload(database, source)` takes a `Uint8Array`, a `Blob`, a Node `Readable` or any async
iterable of `Uint8Array`. It sends `Upload`, then `Data` of a quarter of `ahead` at most, **pulling from
the source only while what was sent is within `ahead` of the last `More`**, which begins at 0: Node's own
backpressure carries the server's credit back to the source. Then `Finish`, and `Uploaded` gives the
length.

- **`Welcome`'s longest upload** (all ones for none, the default) is kept as the bytes are sent, and for a
  source of known length (`Uint8Array`, `Blob`) before a byte goes, so that the library refuses what the
  server would refuse `UploadTooLong` (`uploads.rs`).
- **The bytes the server has not yet taken are kept**, never more than `ahead` (1 MiB), until a `More` takes
  them. So an `Upload` refused with **retry** before any `More` (the server's `TooManyTransactions`) can be
  sent again from a stream, which cannot be read twice; past the first `More` a failure is not run again.

- An `Upload` is a parameter of any transaction on its database **on its connection**: the library refuses
  one of another connection or database before sending. The pool places a transaction on an upload's
  connection when asked (section 12).
- **The caller discards it**, with `upload.discard()` or `await using`, since one upload can fill several
  rows in several transactions. Until then, or the connection's end, its number stays held and a pool
  keeps its connection. After a `Conflict` the transaction runs again with the same upload, nothing sent
  twice.
- **An upload is lost with its connection.** A transaction that uses it is not run again elsewhere: it
  rejects with the `ConnectionError`, and the caller uploads again.
- A failure while sending (`Error`, an aborted `signal`, the source's own error) stops pulling, and an
  upload still being sent is ended by `Discard`.

**Reading.** With `references: true`, a query on one table gives a `Reference` (`length`, a number) in
place of each large value of a BLOB column that is a plain item. `ref.read(offset, length)` sends `Read`,
up to a frame; `ref.stream({ start, end })` is a `Readable` that reads 1 MiB at a time, one read ahead.
Both work while the transaction is open and until the result's `discard()`, which lets go of its
references and of what they take of the transaction's 64 MiB. A reference of a row the transaction has
changed since is refused, `NoSuch`.

## 10. Administrators' requests

`conn.admin`: `createDatabase(name)`, `putProfile(name, { password?, admin, enabled })` (no password
keeps it), `dropProfile(name)`, `listProfiles()`, `stop()`. Refused to a profile that is no
administrator's by the server, not by the library (14). The tests need `createDatabase`.

## 11. Errors

| Class | When | Has |
| --- | --- | --- |
| `DbError` | the server's `Error`, `Ended` or `Goodbye` | `code` (`'Conflict'`), `number` (400), `ended`, `retry`, `details` (`table`, `index`, `column`, `name`, `found`, `part`), `span`, `byteSpan`, `statement` |
| `BatchError` (a `DbError`) | a batch's part failed | `part`, `results` of the parts before |
| `CommitUnknownError` | the connection was lost while a `Commit`, a committing batch or a `Resume` waited, or a commit's `signal` stopped the asking | `cause` |
| `ConnectionError` | the socket closed or failed, a TLS failure, `connect` timed out | `cause`, the `Goodbye`'s `DbError` where there was one |
| `ProtocolError` | the server sent what is no frame or no message | the connection is closed |
| `IntegerRangeError` | an INTEGER read past 2^53 - 1 | `column`, `row` |
| `TypeError`, `RangeError` | a parameter refused before anything was sent | |

- **`span`** is in UTF-16 units of the statement's text, which the library keeps until the last answer,
  and `byteSpan` the server's bytes (22). Of a batch, the text is its failed part's.
- **`codes`** exports every code by name and number, as section 8 of the protocol document lists them.
  A code the library does not know is a `DbError` all the same, `code` its number as text.

## 12. The pool

```ts
const pool = createPool({ ...connectOptions, min: 1, max: 4, perConnection: 8, transactions: 32,
                          waitFor: 30_000, idle: 60_000 });
const tx = await pool.begin('shop');            // waits for a place; its end gives it back
await pool.transaction('shop', fn, { attempts, signal, on: upload });
await pool.batch('shop', statements); await pool.run('shop', sql, params);
const upload = await pool.upload('shop', source, { signal });
await pool.withConnection(async (conn) => { ... });
pool.stats(); await pool.end();
```

**What it pools is places, not connections** (15). Nothing but numbers, uploads and references belongs to
a connection: there is no session state to reset, and no reason to give a transaction a connection of its
own. So:

- **Placing.** A transaction goes on the open connection with the fewest, while it has fewer than
  `perConnection`. Past that on all, another is opened if there are fewer than `max`, and meanwhile the
  transaction goes on the one with the fewest under `Welcome`'s 32. Only with every connection full does it
  wait, first come, first placed, for `waitFor`, then `PoolTimeoutError`.
- **The pool's own cap**: at most `transactions` open at once, uploads being sent counted, since the
  server's 64 count both and are shared with every other client.
- **`pool.begin` resolves once `Began` has come**, unlike a connection's `begin`, so that a
  `TooManyTransactions` from the server (with **retry**) is waited out like a full pool and a new `Begin`
  sent under a new number: statements sent behind a refused `Begin` would only be answered
  `NoTransaction`. `pool.transaction`, `batch` and `run` send their statements behind their `Begin`, and
  such a refusal runs them again whole.
- **Opening**: one connection at a time, so that logins do not queue at the server; `min` kept open. A
  failed open waits from 100 ms doubling to 10 s, random, before the next. A `LoginFailed` or `NotAllowed`
  is not waited out: whoever waits is rejected with it, and `pool.on('error')` hears it.
- **Keeping**: a connection above `min` with no transaction for `idle` is closed. One kept is pinged after
  4 minutes with no frame (17), within the server's 10. A connection out of transaction numbers, or past
  `maxLifetime` if set, takes no more and is closed once empty. **None is closed with a commit in doubt**,
  an upload or a reference still held on it, so an upload never discarded keeps its connection until
  `end()`.
- **Lost**: its transactions fail as section 5 says; the pool forgets it, and opens another as it is needed.
  `pool.transaction` runs a transaction lost before its `Commit` went again on another connection, and
  `pool.batch` and `pool.run` a batch that was never sent; a `CommitUnknownError` is never run again,
  and neither is a transaction placed on an upload's connection (section 9).
- **Pinned work**: an upload and the transactions that use it, and references, need one connection.
  `pool.upload` places an upload as it places a transaction, counts it against `transactions` while it is
  sent, and sends it again on a `TooManyTransactions` before any `More` (section 9); the `Upload` it gives
  keeps its connection until discarded. `pool.transaction(..., { on: upload })` places the transaction on
  the upload's connection, and `pool.withConnection(fn)` lends one connection, still shared, that is not
  closed until `fn` ends.
- **`end()`** begins nothing more, rejects whoever waits, lets open transactions end up to a time given
  (then `destroy`), and closes every connection as `close()` does.
- **`stats()`**: connections opening, open and closing; transactions open; uploads; waiting.

One pool has one profile and one server. The defaults above are first guesses, which step 8's gate sets
(16): on the development PC, 8 and 16 batched transactions at once ran about as fast on one connection as
on 8 or 16, but the numbers moved more between runs than between the two ways (section 17).

## 13. Tests

With `node:test`, in `clients/js/test/`, after `tsc`.

- **Vectors**: each line of `server/vectors/client.txt` and `server.txt` named by hand with the message it
  is, and **a vector that no test names fails the test**, so that a message added to the server fails here
  until the library has it. The client's encoded, compared to the bytes; the server's decoded, compared to
  the message, and encoded again by the tests' codec.
- **Codes**: the table of section 8 of the protocol document, read from the file, against `codes`.
- **Frames**: a stream of frames given one byte at a time and in random cuts; every frame cut at each byte;
  lengths below 9 and past the longest; random bytes: `ProtocolError`, never a crash or a large buffer.
- **Values**: each type both ways; integers at +/-(2^53 - 1) and one past, `-0`, `NaN`, the infinities,
  `real(1)`, the `i64`'s edges as `bigint`s and one past; a lone surrogate refused; bytes that are not
  UTF-8 from the server refused; spans over text with accents and characters past U+FFFF.
- **A scripted server** (`test/support/script.ts`, over `net`): what a real one will not do on demand.
  `Ended` with requests waiting; `Goodbye` in the middle of a result; `InDoubt`, a `Resume` refused
  `TooManyRequests`, then `Committed`; the connection cut while a `Commit` waits; a frame past the longest;
  answers of three transactions interleaved; `More` given slowly, the client never past its credit by a
  byte; numbers held and wrapping past 2^32; a committing batch whose `Commit` part is `InDoubt`, resumed
  under its transaction's number, and the connection cut while it waits; `Goodbye` in place of `Welcome`;
  a `Welcome` with a short longest upload, refused before a byte of a longer `Uint8Array` goes and as a
  stream passes it; an `Upload` refused with **retry** before its first `More`, sent again from the bytes
  kept.
- **In a child process**: `tx.began` and a stream's `columns` failing with nobody waiting on them, and the
  process going on.
- **Against `dbserver`** (`test/support/dbserver.ts`: a scratch directory, `dbserver profile`, then
  `--listen 127.0.0.1:0`, the port read from its line; `DBSERVER` or `server/target/release/`, and a test
  fails, not skips, without it (20)): every statement kind; `Begin` to `Commit` sent without waiting, with a
  failed statement, with the flag and without; more than 64 requests and 64 MiB of them for one
  transaction; a result streamed slowly for longer than the server's 30 s write limit while another
  transaction on the connection commits; `Cancel` and `timeout` on a query and on a write; each commit
  outcome a client can cause, and a conflict run again by the loop; batches of the four shapes, failing at
  the first, a middle and the last part; references of two parts of a batch that leaves its transaction
  open, let go of together; a streamed query that meets an INTEGER past 2^53 - 1 while paused, and its
  `Discard`; `close()` with requests held and not sent; 64 MiB uploaded from a stream and read back by reference, with
  the process's memory looked at; each administrator's request, and each refused to a profile that is no
  administrator; TLS with the authority, with `other-ca.pem` refused, and plain text to a TLS port, with
  no `Login` sent; the server stopped with work open, killed and started again.
- **The pool**: placing at and past `perConnection` and 32; waiting and its timeout; the server's
  `TooManyTransactions`; opening one at a time; a login refused; a kept connection pinged; idle ones
  closed, none with a commit in doubt or an upload; `pool.upload` against the cap, and a transaction on its
  upload's connection; `end()` with work open; a killed server, and work going on once it is back.
- **Soak**: 16 workers through one pool, moving amounts between rows, run again on **retry**, through a
  proxy in the test that cuts connections at random. Each transfer writes a row with its own id, so that a
  `CommitUnknownError` is settled by looking for it: **the total never changes.** `SOAK_SECONDS` lengthens
  it.

**Deliberate breaks**, each seen to fail a named test: the commit's flag not set with a statement
unanswered; a number used again while a paused result holds it; an upload one piece past its credit; the
socket paused for a slow reader; an integral number past 2^53 sent as an INTEGER; a lone surrogate sent as
U+FFFD; a span left in bytes; a commit in doubt or unknown run again; a committing batch in doubt left
unresumed; `tx.began` made with no handler; a stream refused part way left undiscarded; `Ended` passed
over; more than 64 requests sent for one transaction; the pool placing past `Welcome`'s 32; the pool
closing a connection with a commit in doubt; `close()` ending the socket before the last answer.

## 14. Build order

Each step ends with `npm run build` and `npm test` in `clients/js/`, against a `dbserver` built from the
tree, and a report. No step makes a commit.

1. **The package and the protocol**: `package.json`, `tsconfig.json`, `src/protocol/`, the vectors, codes,
   frames and values tests; `package-lock.json` kept, `node_modules/` and `dist/` ignored. The protocol
   document's three gaps (requests waiting limited in bytes too; a `Cancel`'s number passed over;
   `references` refused in a batch that ends its transaction) written in, and anything else the vectors
   show it lacks.
2. **A connection**: `connect`, TLS, numbers, routing, the queues of section 5, `Ended`, `Goodbye`,
   `close`, `destroy`; the scripted server and the `dbserver` harness.
3. **Transactions and statements**: `begin`, `execute`, `query`, `Cancel`, `commit` and `Resume`,
   `rollback`, the errors and spans.
4. **Batches, the loop and the administrators' requests.**
5. **Large values.**
6. **The pool.**
7. **Endings, faults and the soak**, and the deliberate breaks.
8. **Measuring on the laptop server**: a point query and a one-row commit by 1, 8 and 32 workers, through
   the library and through the Rust client (`server/tests/measure.rs`), plain and TLS; three requests
   waited for, three sent together, and one batch; one connection against several for the same
   transactions; the pool at 1, 2, 4 and 8 connections and `perConnection` 4, 8 and 16; a 4 GiB upload and
   read back.
   - The tests run there on Node 22 and 24.
   - *Gate, yours:* Node there (installed by you, or by me with your word), and the pool's defaults.
9. **Documentation and tidy-up** (section 15).

## 15. Documentation

- `clients/js/README.md`, new: the guide for application code, standing on its own, as `docs/client/`
  does for Rust: connecting, values, transactions, the loop, batches, large values, errors, the pool. Every
  snippet run against a `dbserver`.
- `docs/client-implementors/sql-protocol.md`: step 1's gaps.
- `.claude/rules/js-client.md`, new, with `clients/js/**` and this plan as its paths.
  `.claude/rules/server.md`: a change to a message changes the vectors, the protocol document **and the
  JavaScript library**, whose vectors' test fails until it does.
- `AGENTS.md`: a fifth kind of work, writing JavaScript application code (the README alone); the commands;
  the line of `.claude/rules/js-client.md`; this plan's entry. `docs/remaining_work.md`: its entries.

## 16. Later

Entered in `docs/remaining_work.md`, section 5, "The SQL server":

- **Deno and Bun**, which may run it through their Node compatibility; **browsers**, which open no raw
  TCP socket and would need a gateway.
- **Publishing to npm**, and keeping versions.
- **`Welcome` saying more**: uploads at once, the server's cap on transactions, the idle limits, the bytes
  of requests waiting. A change to the server and the protocol.
- **What the server plan leaves** that a library would take up at once: a commit asked after by a token
  once its connection is lost, statements prepared on the server, one statement with many sets of
  parameters.
- **A pool over several servers**, once there are several.
- **Typed rows and a query builder**, over the library.

## 17. What I checked

**Read:** `docs/client-implementors/sql-protocol.md`; `docs/sql-server-plan.md`, its Implementation notes
among it; `server/src/client.rs`; the vectors; `server/src/lib.rs`' `Limits`; the queue of requests in
`worker.rs`; `dbserver`'s usage; `docs/operations.md`, section 10. After the review: `worker.rs`' batch,
its references and `settle`, `session.rs`' `refuse` and its `Cancel`, and `uploads.rs`' permit and longest
upload.

**Run** on the development PC (Windows 11, Node 24.15.0, `dbserver` built from `2584772`, single shape, a
spike of some 230 lines with Node's built-ins alone, in a scratch directory):

| What | Result |
| --- | --- |
| `Hello`, `Login`, `Ping`, `Begin`, an `Execute` of every value type with a named parameter, a `Commit` with its flag, a `Batch`, encoded | the vectors' bytes, 7 of 7 |
| `dbserver DIR --listen 127.0.0.1:0` | listens on a free port, and prints it |
| A login | 111 to 259 ms; 8 at once on 8 connections, 0.67 to 1.44 s in all (4 runs) |
| An INTEGER parameter for a REAL column | refused, `Type` (303), "a value for a REAL column, found INTEGER"; the shell alike, `1.0` taken |
| 1,000 `INSERT`s sent at once in one transaction, then `Commit` | refused `TooManyRequests` (506) past the 64th waiting, the `Commit` too |
| 32 batches kept going at once on one connection, a transaction already open there | `TooManyTransactions` (505), 29,226 times in 4 s; the spike had left one transaction open there, so 33 for 32 places (worked out, not shown) |
| `node:tls` to `dbserver` with `server/tests/certs`, `minVersion: 'TLSv1.3'`, `servername: 'localhost'` | TLS 1.3, authorized; logs in and runs batches |
| The same with `other-ca.pem` as the authority | refused, `UNABLE_TO_VERIFY_LEAF_SIGNATURE` |
| Batched transactions (`Begin`, a point `SELECT`, `Commit`), 4 s each: one at a time | 3,386 to 3,672 a second |
| 8 at once: on one connection; on 8 | 11,619 to 28,645; 14,270 to 24,982 (6 measurements in 4 runs, one through TLS) |
| 16 at once: on one connection; on 16 | 27,259 and 36,834; 22,325 and 5,032 (2 runs) |
| The first server, run on after its first run | 1,242 to 2,938 a second, at 8, 16 and 31 at once (1 run, not explained) |
| `await using` of an object with `[Symbol.asyncDispose]`, plain JavaScript on Node 24 | disposed at the scope's end |

The last row and the spread of the others are why the pool's defaults wait for step 8, on the laptop server.

**Not checked:** anything on Linux, since the laptop server has no Node; Node 22, the oldest the library
is for, since only 24 is installed, and `await using` there; plain text to a TLS port from Node; uploads,
references, `Ended` and `Goodbye` from Node; a Node socket under a write the server holds for 30 s.

## Assumptions

**Decided by you, 6 December 2026:** TypeScript with `typescript` and `@types/node` as development
dependencies alone, and no runtime dependency; Node.js alone.

**All twenty-four confirmed by you as written**, 6 December 2026, in one answer: a review's recommendation
of each with its reason. Its notes are folded in: rows stay arrays (5); a committing batch in doubt is
resumed too, and a `signal` stops the asking (8, section 7); `pool.upload` beside `{ on: upload }` (13,
section 12); keep-alive's first probe after 30 s (19, section 5); the loopback hosts named (23, section 5).
Each with its other choice:

1. **A package of its own in `clients/js/`, named `dbclient`**, not published. *Other choice:* under
   `server/`, or a repository of its own.
2. **One package, the pool a module of it** (`dbclient/pool`) that names the connection's public API alone.
   *Other choice:* two packages.
3. **A number is an INTEGER where it is an integer, else a REAL**; `real(x)` and `integer(x)` say it outright,
   a `bigint` is an INTEGER, and an integral number past 2^53 - 1 is refused. *Other choice:* every number a
   REAL unless wrapped, which an `INSERT` into an INTEGER column refuses.
4. **An INTEGER is read as a number, and one past 2^53 - 1 fails its statement**; `integers: 'bigint'` gives
   every one as a `bigint`. *Other choice:* a `bigint` always, as the protocol document suggests; or a number
   where it is safe and a `bigint` past it, two types for one column.
5. **Rows are arrays**, beside `columns`; `rowMode: 'object'` gives objects, and refuses two columns of one
   name. *Other choice:* objects by default.
6. **`begin` returns the transaction at once**, its statements sent behind its `Begin` without waiting.
   *Other choice:* `begin` waits for `Began`, a round trip more for every transaction.
7. **`commit` sets "only if no statement failed" where a statement had no answer yet.** *Other choice:*
   always, so that a failure the code caught and went past makes the commit `StatementFailed`; or never
   unless asked.
8. **A commit in doubt is resumed by the library** until it has an outcome. *Other choice:* `InDoubt` given
   to the caller, with a `resume()`.
9. **The loop runs again on retry alone**, and the pool's also after a connection lost before the `Commit`
   went; 10 attempts, waits from 2 ms to 250 ms. *Other choice:* also on `CommitUnknownError`, with a check
   the caller gives.
10. **A batch of the library's own transaction is rolled back when a part fails**, and sent again on retry.
    *Other choice:* the open transaction handed to the caller.
11. **A request cancelled is rejected when the server answers it.** *Other choice:* at once, the answer
    dropped, and the transaction's state unknown for a moment.
12. **`execute` gives the whole result, `query` streams it**, two windows of 1 MiB at most held. *Other
    choice:* streaming alone, or a cap on `execute`.
13. **An upload is used only on its own connection**, which the pool places a transaction on when asked
    (`pool.upload` makes one where the pool chooses).
    *Other choice:* the pool finds an upload among a transaction's parameters, which it cannot see before
    the transaction's function runs.
14. **The administrators' requests are in the library.** *Other choice:* left to `dbserver admin`.
15. **The pool shares connections**, a transaction on the one with the fewest. *Other choice:* one
    transaction a connection, as most pools do: a login of some 130 ms for each connection opened, and 32
    times the sockets.
16. **The pool's defaults** (1 to 4 connections, 8 transactions on one before another is opened, 32 in all,
    30 s to wait for a place, 60 s idle) **are set by step 8's gate.** *Other choice:* none; a number to
    start from is needed either way.
17. **A kept connection is pinged after 4 minutes with no frame.** *Other choice:* let the server close it,
    and log in again when needed.
18. **`close()` rolls back what is open and waits for the last answers.** *Other choice:* it waits for the
    caller to end each transaction.
19. **Nothing waits on the client's clock but `connectTimeout`, the pool's `waitFor` and the waits between
    attempts**: a statement's time is the server's `timeout_ms`. *Other choice:* a timeout of the client's
    own on every request.
20. **The tests fail without `dbserver`**, built in `server/` or named by `DBSERVER`. *Other choice:* they
    are skipped.
21. **A string with a lone surrogate is refused.** *Other choice:* sent as U+FFFD, as `TextEncoder` does.
22. **A span is given in UTF-16 units**, the bytes beside it. *Other choice:* the bytes alone.
23. **A plain connection only to a loopback host.** *Other choice:* allowed anywhere with a flag; the server
    refuses a plain listener off loopback anyway.
24. **No formatter or linter.** *Other choice:* Prettier as a third development dependency.

## Implementation notes

Built on 6 December 2026, steps 1 to 7 and 9, on the development PC (Windows 11, Node 24.15.0, npm
11.12.1, `dbserver` built from the tree in `server/target/release/`), and step 8 the same evening on
the laptop server, Node installed there with your word. **Step 8's gate**: you kept the pool's
defaults as built (1 to 4 connections, 8 transactions on one before another is opened, 32 in all, 30 s
to wait for a place, 60 s idle), on 6 December 2026, after the measurements below. No commit was made.

**The package.** `clients/js/`, as section 3 has it, with `bench/measure.ts` beside `src/` and `test/`
(step 8's measurements, `npm run measure`). Its development dependencies are `typescript` 7.0.2, the
release npm gives now (the compiler written in Go; its own platform package comes with it), and
`@types/node` 22.20.7, the types of the oldest Node it is for. `npm test` builds and runs
`dist/test/unit/` and `dist/test/server/`; `npm run test:unit` the first alone. `.gitignore` takes
`clients/js/node_modules` and `clients/js/dist`; `package-lock.json` is kept. `.claude/rules/js-client.md`
is new.

### Each step

1. **The protocol and its tests.** `src/protocol/` (`frames.ts`, `values.ts`, `messages.ts`,
   `codes.ts`), with the tests of the vectors (every line of both files named by hand; a vector no test
   names fails), the codes (the table of the protocol document's section 8, read from the file), frames
   (a byte at a time, 200 random cuttings, each frame cut at every byte, lengths below 9 and past the
   longest, 2,000 runs of random bytes, counts past what the bytes hold) and values (each section 13
   asks for). A frame's numbers are put in when it is sent (`setNumbers`): the body is made at the
   call, so that a value refused is refused at once. The protocol document's three gaps are written in
   (requests waiting limited in bytes too; a `Cancel`'s own number passed over; references refused in a
   batch that ends its transaction, and a batch's references held under its one number). The vectors
   showed nothing else missing.
2. **A connection.** `src/connection.ts`: TLS 1.3, `Hello`, `Welcome`'s limits, `Login` (a frame past
   4 KiB refused before it goes), numbers, routing, the queues of section 5, `Ended`, `Goodbye`,
   keep-alive at 30 s, `ping`, `close`, `destroy`, and `conn.state`, a snapshot the pool reads. The
   scripted server (`test/support/script.ts`), the `dbserver` harness (`test/support/dbserver.ts`) and a
   proxy (`test/support/proxy.ts`).
3. **Transactions and statements**: `src/transaction.ts` and `src/result.ts`. `await using` on Node 22:
   TypeScript lowers it for `ES2022` (`__addDisposableResource` in the output, checked); Node 22 itself
   was not run (below).
4. **Batches, the loop and the administrators' requests**: `src/batch.ts`, `src/retry.ts`,
   `src/admin.ts`.
5. **Large values**: `src/large.ts`.
6. **The pool**: `src/pool.ts`, which imports `./index.js` alone.
7. **Endings, faults, the soak and the deliberate breaks.** 100 tests, all passing (`npm test`, the
   files in parallel; each file of `test/server/` starts its own `dbserver`). The soak
   for 10 s (the default): 2,544 to 3,592 transfers, 25 to 26 connections cut, 38 to 43 commits
   unknown, of which 11 to 17 had been made, the total unchanged; for 60 s
   (`SOAK_SECONDS=60`): 23,994 transfers, 137 cuts, 216 unknown (71 made), the total unchanged. 64 MiB
   uploaded from a stream and read back by reference: the process's memory, its garbage collected,
   grew by 18.2 MiB at the most.
8. **Measuring on the laptop server** (below): Node 22.23.5 and 24.15.0 installed from nodejs.org's
   tarballs, their checksums checked, under `~/node/` (no system install); the tree copied to
   `~/db_work/db-js/`, `dbserver` built there, `npm ci`; `npm test` passing whole on both. Two tests
   were changed for it: the README's test lowers a snippet's `await using` with the package's own
   TypeScript where Node is below 24, as section 6 and the guide say Node 22 needs; and the soak cuts a
   connection every four logins' time on average (400 ms at the least), since logins there took 420 to
   480 ms beside the other test files and cuts every 400 ms starved the pool's openings. The
   measurements also run point queries through the pool (commits were the disk's to pace), and
   `bench/roundtrip.ts` times one request at a time. A run on the development PC is below too, for
   reference only.
9. **Documentation**: `clients/js/README.md`, every snippet of it run as written, in order, against a
   `dbserver` with TLS, and what each `console.log` line's comment says it prints looked for in what it
   printed (`test/server/readme.test.ts`); the protocol document's gaps (step 1);
   `.claude/rules/js-client.md`; the line of `.claude/rules/server.md` (a change to a message, a code
   or a limit a client keeps to reaches the library too); `AGENTS.md` (a fifth kind of work, the
   commands, the rules line, this plan's entry); `docs/remaining_work.md`, sections 1, 2, 3 and 5.

### Where the code departs from the plan, or says more

- **Numbers are given when a request is sent**, not when it is asked for: a `Begin` held for a place
  must not take a transaction number below one sent after it, since the server closes a connection
  whose transaction numbers do not rise (`Number`).
- **The hold-back rule** counts requests sent and not answered to their last, the one running among
  them, against `Welcome`'s 64: one below what the server's queue takes, so never refused.
- **A request stopped by its `signal` before it was sent** is taken out of its queue and rejected with a
  `Cancelled` of the library's; no `Cancel` goes.
- **`query` asks for the next window at once after the first**: the rule (a `Fetch` once the rows of the
  windows before the last are taken) holds the window being read and the next, two at the most.
- **A reference of a result discarded** is refused before anything is sent (`TypeError`): its number may
  be another request's by then.
- **`tx.batch(..., { commit: true })` that fails before its `Commit`** leaves the transaction open and
  usable, as the server does.
- **A call on a transaction whose connection is lost** rejects with the connection's `ConnectionError`.
- **An INTEGER past 2^53 - 1 in a batch's results** rejects the batch with `IntegerRangeError` though it
  ran, a `Commit` among its parts committed; the guide says so.
- **A bare connection out of transaction numbers closes itself** once its transactions end (section 5
  has the connection begin no more and be closed; the pool's closing it is the same rule).
- **Found by the review at the end**: `close()` waited for the server's side to close with a timer of
  5 s that it left running, so a process lived on 5 s after its last connection closed (the README's
  snippets took 5 to 8 s each). The timer is cleared and kept from holding the process, and a test runs
  a connection and a pool in a process of their own and looks at how long it lives after their end.
- **A handler of the library's that fails on an answer** closes the connection, its requests told why
  (`ConnectionError`, the failure its `cause`), rather than throw into the application's process.
- **Said more than the plan**: `Transaction.ending`, `.done` and `.endedBy`, and `Connection.state`, for
  the pool to name the public API alone; the pool's `pingAfter` (4 minutes) and `maxLifetime` options;
  `end({ timeout })` 10 s by default; an upload's `attempts` (10), and a `Blob` or a plain iterable as
  its source; `LoginFailed` thrown as the `DbError` itself, any other refusal before login as a
  `ConnectionError` holding it; a `ProtocolError` closes the connection and is the `cause` of the
  `ConnectionError` its requests are given.
- **The tests**: the SQL the server takes needs a `FROM` in every `SELECT`, which the snippets and tests
  keep to. A rejection nobody handles yet fails a `node:test` test, so the tests attach their handlers
  before a kill. `DBCLIENT_ROOT` names the repository for a copy of the package run elsewhere (the
  deliberate breaks).

### Deliberate breaks

Each made in a copy of the package, built, and the named test run against it (a script in the
scratchpad, not kept), the first seventeen in one run after the last change to the source and the
tests, and the eighteenth, which came with the review's last finding, alone just after it: each failed
its test, and the copy was then put back. Three of them first went unseen, and the tests were made to see
them: the credit test gives `More` only once the client has stopped at its credit; the slow reader
stops for 35 s at once, with another transaction committing beside it on the connection; the pool's
commit-in-doubt test looks at the pool's own `closing` count, since `close()` waits for a commit in
doubt itself.

| Break | The test that failed |
| --- | --- |
| The commit's flag not set with a statement unanswered | the commit's flag is set where a statement had no answer yet |
| A number used again while a paused result holds it | a paused result and a request waiting keep their numbers from every other request |
| An upload one piece past its credit | an upload never goes past its credit by a byte, More given slowly |
| The socket paused for a slow reader | a result read slowly for longer than the server's 30 s write limit, another transaction committing beside it |
| An integral number past 2^53 sent as an INTEGER | a number is an INTEGER where it is integral, and refused past 2^53 - 1 |
| A lone surrogate sent as U+FFFD | a string with a lone surrogate is refused, not sent as U+FFFD |
| A span left in bytes | spans in bytes are given in UTF-16 units of the statement |
| A commit in doubt not resumed | a commit in doubt is resumed, again after TooManyRequests, until it has an outcome |
| A commit unknown run again | the loop does not run again a transaction whose commit is unknown |
| A committing batch in doubt left unresumed | a committing batch whose Commit part is in doubt is resumed under its transaction's number |
| `tx.began` made with no handler | tx.began and a stream's columns failing with nobody waiting leave the process going on |
| A stream refused part way left undiscarded | a streamed query that meets an INTEGER past 2^53 - 1 while paused ends with the error, and lets go of the rest |
| `Ended` passed over | Ended with requests waiting rejects each with why it ended, its NoTransaction the cause |
| More than 64 requests sent for one transaction | 1,000 statements of one transaction sent at once, past the 64 the server lets wait |
| The pool placing past `Welcome`'s 32 | the pool places no more on a connection than Welcome's transactions |
| The pool closing a connection with a commit in doubt | the pool closes no connection with a commit in doubt |
| `close()` ending the socket before the last answer | close() rejects at once what is held and not sent, and waits for the last answers |
| `close()` leaving its timer to keep the process alive | a connection closed and a pool ended keep the process alive no longer |

### Step 8's measurements on the laptop server

Ubuntu 24.04, 8 processors, 15 GiB, a single-shape system that syncs, the data under `~/db_work/tmp`;
`dbserver` and the Rust measurement built from the same tree. The library's
(`MEASURE_SECONDS=5 MEASURE_UPLOAD_MIB=4096 node dist/bench/measure.js`, Node 24.15.0) beside the Rust
client's (`MEASURE_SECONDS=5 cargo test --release --test measure -- --ignored --nocapture` in
`server/`, a client a thread, each on a connection of its own, the server in its process); a second
each, the median in ms after it. One run each.

| A point query | 1 worker | 8 workers | 32 workers |
| --- | --- | --- | --- |
| Rust, plain: three requests waited for | 1,015 (0.83) | 16,106 (0.48) | 18,578 (1.7) |
| Rust, plain: a batch | 1,682 (0.30) | 22,679 (0.33) | 22,853 (1.4) |
| Rust, TLS: three requests, a batch | 2,010, 1,193 | 14,907, 21,772 | 17,041, 21,643 |
| The library, plain, a connection each: three waited for | 414 (2.5) | 8,350 (0.91) | 8,142 (3.6) |
| the same, three sent together | 673 (1.5) | 12,195 (0.57) | 12,062 (2.6) |
| the same, one batch | 654 (1.5) | 13,027 (0.66) | 13,185 (2.2) |
| The library, plain, all on one connection: three sent together | 690 | 16,697 (0.45) | 22,357 (1.4) |
| the same, one batch | 779 | 17,153 (0.45) | 22,683 (1.4) |
| The library, TLS, a connection each: three sent together, one batch | 827, 676 | 9,667, 10,808 | 9,455, 10,799 |
| The library, TLS, all on one connection: the same | 677, 866 | 12,442, 13,544 | 16,137, 17,382 |

| A one-row commit | 1 worker | 8 workers | 32 workers |
| --- | --- | --- | --- |
| Rust, in process | 182 | 195 | 216 |
| Rust, through the server, any way | 158 to 169 | 213 to 217 | 132 to 231 |
| The library, any way, plain or TLS, a connection each or one | 67 to 169 | 198 to 231 | 210 to 232 |

| Through the pool, 32 workers, `min` = `max` | 1 connection | 2 | 4 | 8 |
| --- | --- | --- | --- | --- |
| A point query, `pool.transaction` | 18,119 to 19,597 | 19,084 to 19,766 | 18,579 to 18,688 | 15,925 to 16,121 |
| the same, `pool.run` | 21,327 to 21,792 | 21,228 to 22,260 | 21,539 to 21,593 | 19,694 to 19,815 |
| A one-row commit, `transaction` or `run` | 213 to 229 | 212 to 230 | 222 to 237 | 208 to 242 |

(each range over `perConnection` 4, 8 and 16; with every connection open from the start, it decides
nothing but when another would be opened.)

- **On one connection the library carries 32 workers' point queries as fast as the Rust client does on
  32** (22,357 and 22,683 a second against 18,578 and 22,853), and **on a connection each it carries
  little more than half** (12,062 and 13,185): many sockets cost Node's one thread more than they gain.
  TLS alike (17,382 on one against 10,799). What section 12 assumed: share the connections.
- **Through the pool, 1 to 4 connections carry the same** (18,119 to 19,766 by `transaction`, 21,228
  to 22,260 by `run`), **and 8 carry less** (15,925 to 16,121, 19,694 to 19,815). `perConnection`
  changes nothing measured here.
- **Commits are the disk's to pace**: some 160 a second alone and 210 to 240 at once, the library's,
  the Rust client's and in process alike, whatever the pool's settings.
- **One worker alone is the laptop's power management, not the library**: a ping's round trip takes
  0.047 ms there as here, but a point query sent one at a time 1.26 to 1.40 ms, and 0.21 to 0.28 ms
  with two other processors kept busy (`bench/roundtrip.ts`, the governor `schedutil`), as on the
  development PC (0.20 to 0.23 ms).
- **4 GiB uploaded from a stream**: sent in 126.9 s (32 MiB/s, the source's bytes hashed on the way),
  stored by its commit in 4.1 s, read back by reference in 38.8 s (106 MiB/s), the same bytes; the
  library's process 157 MiB resident at the end. The Rust client's 4 GiB through `dbserver`
  (`LARGE_MIB=4096 cargo test --release --test large_values`): 93.3 s up (44 MiB/s), 93.8 s back.
- **The tests there**: `npm test`, 100 of 100 on Node 24.15.0 and on 22.23.5, some 48 s each; the
  soak 879 and 962 transfers in 10 s, 7 and 8 cuts, the total unchanged.

### Step 8's measurements on the development PC, for reference only

`MEASURE_SECONDS=2 MEASURE_UPLOAD_MIB=1024 node dist/bench/measure.js`, one run, Windows 11, a
single-shape system that syncs; a second each, median in ms. Not the gate's numbers, which are the
laptop server's.

| What | 1 worker | 8 workers | 32 workers |
| --- | --- | --- | --- |
| A point query, plain: three requests waited for | 5,177 (0.18) | 19,227 (0.39) | 18,525 (1.69) |
| the same, three sent together | 8,767 (0.10) | 31,909 (0.23) | 30,949 (1.00) |
| the same, one batch | 8,107 (0.11) | 32,928 (0.22) | 31,562 (0.98) |
| the same, three sent together, all on one connection | 8,651 | 37,139 | 42,712 |
| the same, one batch, all on one connection | 8,103 | 35,062 | 46,144 |
| A point query, TLS: three sent together | 7,471 | 25,114 | 24,503 |
| the same, all on one connection | 7,740 | 24,926 | 32,698 |
| A one-row commit, plain or TLS, any way | 845 to 998 | 902 to 941 | 636 to 896 |

- **One connection carried 32 workers' point queries faster than 32 connections did** (42,712 and
  46,144 a second against 30,949 and 31,562 plain; 32,698 against 24,503 TLS): what section 12 assumed.
- **Commits were the system's to pace**, some 900 a second however they were sent, and so were the
  pool's 24 runs (1, 2, 4 and 8 connections, 4, 8 and 16 a connection, `transaction` and `run`): 644
  to 725 a second, none apart from the others. The development PC cannot set the pool's defaults.
- **An upload of 1 GiB** from a stream: sent in 14.8 s (69 MiB/s), stored by its commit in 0.5 s,
  read back by reference in 9.0 s (114 MiB/s), the same bytes; the process's resident memory 113 MiB at
  the end.

### Not checked

- **Node 22 on Windows**, and any Node but 22.23.5 and 24.15.0: Node 22 ran on the laptop server alone.
- **The deliberate breaks on Node 22 or Linux**: they were run on the development PC.
- Once, in the first full run, the file of the scripted commits failed before any of its tests reported,
  with nothing said of why; it did not fail again in four full runs and five runs of the file alone. The
  scripted server was made to cut its connection when a script fails, and to take a frame that is no
  frame without throwing.

### A review before building (6 December 2026)

A review of the plan against the server's code found the following, each checked there and folded into the
section named:

| Finding | Where |
| --- | --- |
| A batch's `Commit` part in doubt is kept by the server under the batch's transaction number (`worker.rs`, `settle`); left unresumed, nobody could ask after it | sections 7 and 8 |
| `tx.began` and a stream's `columns`, rejected with nobody waiting on them, would end the process | section 6 |
| `execute`'s result needs `discard()` for its references; a batch's references are held under its one request number | sections 6 and 8 |
| No `pool.upload`: an upload counted against the cap had to go through `withConnection` | section 12 |
| A stream refused part way (`IntegerRangeError`) must send `Discard` | section 6 |
| A plain listener says `Goodbye` before `Welcome` (`session.rs`, `refuse`) | section 5 |
| `Welcome`'s longest upload, kept by the library | section 9 |
| What `begin`'s `signal` covers | section 6 |
| Keep-alive's first probe left to the system | section 5 |
| `await using`: its type in `tsconfig.json`, and its syntax on Node 22 | section 6 |
| `close()` with requests held and not sent, and with a commit in doubt | section 5 |

Added beside them: an upload refused with **retry** before its first `More` is sent again from the bytes
kept, so that `pool.upload` can wait out `TooManyTransactions` with a stream (section 9).

### A review after the build (6 and 7 December 2026)

A review of the built library gave the findings below. It read the source whole and checked the protocol,
the tests and the benchmarks against the server's code. Each finding was checked against the code and the
server before it was fixed, and each fix has a test but three, which no test looks at: the pool's `sleep`
letting go of its listener, a `Read` and an upload's pieces sized by `Welcome`'s frame (the server gives
64 MiB, the constant), and the writer's growth floored. The verdict says where a finding held only in
part.

| Finding | Verdict | Done |
| --- | --- | --- |
| An upload whose source throws, or gives what is no bytes, skipped its `Discard`: the server's upload, a place and the number stayed taken, and `close()` waited for its answer | held | The source's failure stops the upload as an abort does: `Discard` sent, the upload's answer waited for, the source's error thrown. Tested scripted, and against `dbserver`: nothing waits after it, four uploads go at once, `close()` returns at once |
| A statement that is no string loops in `Writer` | in part: `Buffer.allocUnsafe(NaN)` throws on Node 22 and 24 alike, a `RangeError` of Node's, not a hang; an object with a negative `length` did loop | The frame's size is taken only from a string, the text checked as it is written (`TypeError`), and the writer's growth floored at 64 bytes |
| A frame past the longest is not refused before it is sent (`Welcome`'s, and 4 KiB for `Hello`); a frame's 2^20 values are not counted; reads and an upload's pieces sized by the constant | held: section 5 has a frame refused before it is sent, and the server closes the connection on one, every transaction on it failing | `Connection._check`, called by the calls whose frames can be long before they change a transaction (a statement, a stream, a batch in a transaction before it is marked committing, a batch of its own before its transaction is made), and in `_request` for the rest, a `Begin` refused so ending its transaction; `messages.ts` counts the values of a frame across a batch's parts, 2^20 taken; a `Read` and an upload's pieces sized by `Welcome`'s frame |
| A `Begin` held for a place and placed by `#placeFreed` skipped `#takePlace`'s checks: sent after a `Goodbye`, and past the last transaction number numbered 2^32, which threw in the handler and closed the connection | held | `#placeFreed` sends no `Begin` after a `Goodbye` or `close()`, what is held failing as the connection ends, and ends one with no number left as `#takePlace` does |
| `pool.transaction(..., { on })` waits `waitFor` for a connection that can never take it | held | Rejected at once, `ConnectionError`, where the connection is lost, is not the pool's, or begins no more. One past `maxLifetime` still takes the transactions pinned to an upload it holds: the upload keeps it open anyway (section 12), and refusing would leave the upload of no use |
| Rows as objects in a batch took two columns of one name, the second over the first | held | Refused, `TypeError`, as `execute` and `query` refuse them, once the batch has run, as an `IntegerRangeError` is |
| A committing batch resumed after doubt passed over its `IntegerRangeError` | held | Thrown after the commit, as without doubt |
| A stream's abort listener stayed after its end | held, and the pool's own `sleep` kept its listener once its timer fired | Removed at every end of a stream (its last answer, a failure, cancelled, let go of); the pool's `sleep` as `retry.ts`'s |
| A signal aborted already: the statement was sent, then cancelled | held for `execute` and `query`; the loops' `signal` stops them between attempts, as section 7 and `RetryOptions` say, by design | Refused before anything is sent, `Cancelled`, as a request held is. The pool's calls refuse it too, before they wait for a place, but with the signal's own reason (`AbortError`), as a wait for a place stopped by it always was: left as it is, and entered in `docs/remaining_work.md` |
| A batch's `signal` does not cancel it; `tx.batch`'s type has none | held: `conn.batch`'s stopped the loop and the asking after doubt alone | **Said more than the plan** (section 8 had no signal): `BatchOptions.signal`. A batch not sent is taken back (one waiting for a place drops its transaction); one sent gets `Cancel`, which the server's `batch` looks at before each part, a `Commit` begun not stopped. A batch of its own transaction is then rolled back and not run again. Tested scripted, and against `dbserver` with a statement only a stop ends |
| A request of no bytes was sent with a frame's worth of bytes waiting, which the server refuses (`Queue::push`, `waiting.bytes >= MAX_FRAME`) | held | Held back once the bytes waiting reach the frame; the protocol document's section 2 says the server's rule now |
| `close()` called twice rolled back twice; `pool.end()` called twice returned at once; `end()` did not wait for the callers of `withConnection` | held | A second `close()` waits with the first, its `signal` still destroying, and `close()` rolls back no transaction whose `Rollback` went; a second `end()` waits with the first, and `end()` waits for the callers of `withConnection` within its `timeout` |
| The killed-server pool test raced its statement against the kill, and its transaction was never run again | held | The kill is made inside the transaction's function; the test asks for two runs |
| The proxy kept every byte a soak sent; the memory test's sampler was not stopped on a failure; a `dbserver` that failed to start was left running, its directory kept | held | The proxy records only where asked (the TLS test); `t.after` stops the sampler; `serve` kills what failed and `start` removes its directory |
| Tests missing | held | Added: `connectTimeout`; a `Hello` past 4 KiB; a fifth upload held until one ends; `close({ signal })`; `withConnection`; `maxLifetime`, a connection retired and closed once empty; a pinned transaction not run again on another connection; `Resume` answered `Conflict`, `UniqueViolation` and `NoSuch`; an upload of another connection |
| A string parameter checked twice; `firstRequest` and `lastTransaction` not marked `@internal`; dead `#waiters` in the scripted server; `measure.ts` dividing by the time asked for, not the time taken, and taking a run for granted | held | Fixed |
| The guide's `err.part` | held | It says a batch's own `Begin` is part 0 in `conn.batch` and `conn.run`, and says too what a batch's `signal` does, that a signal aborted already sends nothing, and what a pinned transaction does: added to the user's rewrite of the guide, then put in the user's own words |
| Step 9 says every snippet runs against `dbserver` with TLS | the user rewrote the guide and its test since: each snippet runs against a plain server, or one with TLS where it names `tls` | Recorded here; step 9 stands as built |


**Its runs.** `npm test` has 126 tests now, 100 before: the new ones in `script-connection`,
`script-commit`, `script-upload`, `script-pool`, `values` and a file of their own, `script-signals`,
and against `dbserver` in `large`, `batches` and `pool`. All passed on the development PC (Node 24.15.0)
and on the laptop server under Node 24.15.0 and 22.23.5, the README's snippets in the user's last
version among them.

**Its breaks.** Each fix was broken once in a copy of the package, built, and its named test run against
it (a script in the scratchpad, not kept), on the development PC; each failed its test, and the copy was
then put back. Three breaks did not build as first written and were written again. One went unseen at
first, and its test was made to see it: a pinned transaction run again after its connection was lost
meets the pool's refusal at once, so the test now asks that the caller gets the loss itself. The six
breaks whose tests changed after they ran (the signals' and the batches' against `dbserver`) were run
again against the tests as they stand, and the first eighteen breaks against the source as the review
left it, the one of `close()` written again where its code had moved: each failed its test.

| Break | The test that failed |
| --- | --- |
| An upload's failing source not caught | a source that fails stops its upload (scripted); an upload whose source fails is ended, and leaves no slot taken nor anything waiting (against `dbserver`) |
| A frame past the longest not refused | a request past Welcome's longest frame is refused before it is sent, and the connection goes on; a Hello past 4 KiB is refused before it is sent |
| A committing batch's frame checked only once it is marked committing | a request past Welcome's longest frame is refused before it is sent, and the connection goes on |
| More values than a frame holds not refused | a request of more values than a frame holds is refused, the most taken |
| A statement's length taken before it is known to be a string | a statement that is no string is a TypeError, never a frame |
| A held `Begin` sent after a `Goodbye` | a Begin held for a place is not sent after a Goodbye, and fails as the connection ends |
| A held `Begin` numbered past the transaction numbers | a held Begin is refused once the transaction numbers run out, never numbered past them |
| A request of no bytes sent with a frame's worth waiting | requests waiting whose bytes reach Welcome's frame hold back the next, one of no bytes too |
| `close()` rolling back a transaction whose `Rollback` went | close() called twice rolls each transaction back once, and not one whose Rollback went |
| A second `close()`'s signal not listened to | close()'s signal destroys the connection, a second call's too |
| `connectTimeout` not kept | connecting that takes longer than connectTimeout fails |
| Five uploads at once | a fifth upload waits until one of the four at once ends |
| An upload of another connection sent | an upload of another connection is refused before anything is sent |
| A pinned transaction waiting for a connection that can never take it | a transaction on an upload's connection that can never take it is refused at once |
| A pinned transaction refused past `maxLifetime` | an upload's connection past maxLifetime still takes the transactions pinned to it |
| A pinned transaction run again elsewhere | a transaction on an upload's connection is not run again elsewhere when that connection is lost |
| A connection past `maxLifetime` taking more | a connection past maxLifetime takes no more, and is closed once empty |
| A second `end()` returning at once; `end()` not waiting for `withConnection` | end() called twice waits with the first, and for the callers of withConnection |
| A transaction lost before its `Commit` not run again by the pool | a killed server: work fails, and goes on once it is back |
| Two columns of one name taken as objects in a batch | rows as objects refuse two columns of one name in a batch, as a statement does |
| A batch resumed after doubt passing over its `IntegerRangeError` | a committing batch resumed after doubt still refuses an INTEGER past 2^53 - 1 |
| A batch's signal not listened to | a batch's signal sends Cancel for it once sent, and takes it back while it is held (scripted); a batch's signal cancels it running (against `dbserver`) |
| A batch, and a statement, with a signal aborted already sent | a signal aborted already sends nothing |
| A stream's signal listened to after its end | a signal is listened to only while its work runs |

One break is not seen, and cannot be: a second `close()` running the close again in place of waiting
with the first. What keeps a transaction from being rolled back twice is the check on a `Rollback` sent,
whose break is seen; the second call's waiting with the first only saves running the close twice.

**On the laptop server** the file of the signals' tests hung twice in a full run, its tests passing
alone: a fault of a test, not of the library. The test of a signal aborted already had its script
look for 300 ms for frames that should not come while the client waited 300 ms before committing, and
under the load of a full run the `Commit` came within the window; it now asks that the frame after the
`Begin` be the `Commit`, frames coming in order. Looked at then too: the script of the streams' test
would answer a `Cancel` (sent where a stream is left before its `Done` has come) with an `Ok` of request
0, which the library takes for what is no message; it answers a `Cancel` with nothing now, as a server
does. A test that failed left its scripted server open, which kept its file running until the
runner's timeout: at the user's word, `test/support/script.ts` now closes after each test whatever
scripted server is still open, which cuts the library's connections to it too. A file of two tests
failing so, one with a connection and a transaction open and one with a pool, ended at once with both
failures, where with the hook taken out it was still running when killed after 60 s. And under Node 22 there the test of a batch's signal against `dbserver` failed once at its last check,
no transaction left on the connection: the library sends the rollback of a batch of its own transaction
that failed and does not wait for it, and its answer came after the next request's. The test now waits
for it, within a bound.
