# A TCP server for SQL clients: implementation plan

`db::sql` runs SQL for code in the same process as the system. This plan adds a server that
runs it for clients over TCP: a client logs in, begins transactions, runs SQL in them, and
commits or rolls back, with a failed commit reported. Several transactions can be open on one
connection, their requests interleaved, and each connection has its own profile. A running
statement can be stopped, and several statements, with their begin and commit, can go as one request.

```text
client                                        server
Hello, Login ann                       -->
                                       <--    Welcome, Ok
Begin    r1 t1 "shop"                  -->    two transactions, each on a thread of its own
Begin    r2 t2 "shop"                  -->
Execute  r3 t1 UPDATE stock ...        -->
Execute  r4 t2 SELECT ... (slow)       -->
Commit   r5 t1                         -->
                                       <--    Began r1, Began r2
                                       <--    Done r3 (1 row changed)
                                       <--    Committed r5        t1 ends while t2 still runs
                                       <--    Columns r4, Rows r4, Done r4

  r: the request's number; t: the transaction's. The client chooses both.
```

**Status:** written on 3 December 2026 against `8cf4da9`, and **built on 4 December, all ten steps**
([Implementation notes](#implementation-notes)). You settled three points
before it was written, marked **(decided)**, and confirmed the first sixteen
[assumptions](#assumptions) as written the same day, the last four with section 7, large values,
which was added at your request. On 4 December 2026 stopping a statement became a
plan of its own, `docs/sql-stop-plan.md`, where a write that is stopped ends its transaction. The
same day this plan took in what it gives (section 5) and batches (section 4), both at your request.
Of the six assumptions they brought (17 to 22) you confirmed five as written and decided one
otherwise (18). None is open.

In short:

1. **The server hosts the system** in its own process, in any shape. It is generic over
   `magoi::Connector`, so it can join a distributed cluster once the block, partition and
   lookup services can be reached over a network, which is a plan of its own **(decided)**.
2. **A crate of its own**, `server/`, above `db::sql`. It takes `rustls` for encryption
   **(decided)**; `db` and `sqlparse` keep no dependencies.
3. **A small binary protocol** (section 4), written down with test vectors, as the only thing
   a language library needs.
4. **A thread for each open transaction** (section 5). `tables::Tx` is `Send` and every call
   on it blocks, so transactions on one connection run side by side.
5. **A running statement can be stopped** (section 5): by its client, by a time limit, by a limit on
   its memory, or because its client has gone.
6. **A batch is one request** (section 4) that can begin a transaction, run statements in it and
   commit it. It stops at the first that fails, and then never commits.
7. **Commit outcomes are distinct** (section 6): a conflict worth running again, a broken
   unique key, a commit in doubt. The server never runs a transaction again.
8. **Profiles in the database** **(decided)**, in a reserved partition (section 8). Permission
   groups are not built, but every request passes the one check they will need (section 9).
9. **A file larger than memory can be stored and read back** (section 7), streamed both ways.
10. **Small changes below the server** (section 10), one of them that a value can be stored without
    being held in memory. How a statement stops is a plan of its own, `docs/sql-stop-plan.md`, built
    first.

Ten things are easy to miss:

- **A running statement has to be stopped**: `docs/sql-stop-plan.md`, built on 4 December 2026. A cross
  join of 1,300 rows with itself took 0.48 s (run), so one of 100,000 rows would hold a thread for
  about 45 minutes after its client had gone.
- **The profiles sit in the system the clients query.** Without a rule, any client could begin
  on their partition and read the hashes or make itself an administrator.
- **Transactions past the pool use up addresses.** `Magoi` keeps 8 idle client sets by default.
  Each transaction beyond them makes a set on two new addresses, never reused; at 1,000 such
  transactions a second the 4.28 billion run out in about 25 days, and `LocalConnector` panics.
  So the server sets `max_idle_sets` to its cap on open transactions.
- **On Windows, a read cannot be woken or timed safely.** `shutdown` from another thread left a
  blocked `read` waiting 120 s, and a `read` with a timeout failed with OS error 997 in 2 runs
  of 4. `peek` with a timeout, then `read`, lost nothing.
- **`rustls` has one state for both directions**, behind `&mut`. Reading and writing at once
  needs a lock that is never held across a socket call (section 5).
- **A statement that names a large column loads the value whole.** `SELECT data` of a 300 MiB
  value took 2.0 s and held it in memory; a count, an `UPDATE` of another column and a `DELETE`
  of that row took a millisecond or less (run). So the cap on a result is checked against a
  value's length before it is read.
- **`BEGIN`, `COMMIT` and `ROLLBACK` are messages, not SQL**, in a batch too. `BEGIN` does not parse,
  the other two are `Unsupported`, in a text that names a Rust call, and a text holds one statement.
- **A refused statement does not end its transaction**, unlike PostgreSQL. A client that sends
  `INSERT`, `INSERT`, `Commit` without waiting could commit half, so `Commit` has a flag for it. A batch
  never does, but one that fails leaves its transaction open, and the client has to end it.
- **A span counts bytes of UTF-8**, and a JavaScript string is UTF-16. The protocol document
  says so, or carets land in the wrong place.
- **A directory has one owner.** While the server runs, the `sql` shell, `admin reshape` and a
  plain copy need it stopped, so anything an operator does live goes through the server.

## 1. Terms

- **Profile**: a name and password a connection logs in with.
- **Database**: a partition of type `tables`, as clients see it. A transaction has one, since
  no transaction spans partitions.
- **Request**: a message from the client that gets an answer.
- **Worker**: the thread that runs one open transaction's requests.

## 2. What exists

- `Magoi::local(dir, config)` is the only public way into a system, and runs all of it in one
  process. `Connector` is public; a `Magoi` over another connector can be made only inside
  `db` (`with_connector`), and only the tests do.
- `tables::Db` is cheap to clone and shared by threads. `tables::Tx`, `sql::Prepared`,
  `sql::ResultSet` and `sql::Error` are `Send` (compiled).
- `sql::execute` holds a whole result in memory.
- Commits: `magoi::Error::{Rejected, InDoubt}`, `tables::Rejection::of`, and
  `tables::worth_another_attempt`.

Sockets between the system's own services stay unbuilt (`docs/remaining_work.md`,
"Networking"). Nothing here decides how nodes find or trust each other.

## 3. The crate

```text
server/
  Cargo.toml        package `dbserver`: db, rustls, ring
  src/lib.rs        Server<C: Connector>, Config
  src/protocol.rs   frames, messages, values, error codes; no I/O
  src/stream.rs     a socket, plain or TLS: one reader, one writer
  src/session.rs    one connection: login, and each request to its transaction
  src/worker.rs     one transaction: its queue, statements and end
  src/profiles.rs   the reserved partition, hashing, the cache
  src/client.rs     a blocking Rust client, for the tests and the command line
  src/main.rs       the binary `dbserver`
  vectors/          frames as hex, for the tests and for language libraries
```

- It is a workspace member but not a default one, so `cargo test` and `cargo clippy` at the
  root build what they build today. Its own: `cargo test -p dbserver`.
- `rustls` 0.23 without its default features, with `std` and `ring`, TLS 1.3 only. `ring`
  is also named directly, for PBKDF2 and secure random bytes, so it adds nothing to the tree.
- The server is an application, not a `Service`, so the rule that services never block or read
  a clock does not bind it. It names `db::sql`, `db::model` and `db::magoi` alone.

```text
dbserver DIR [--listen 127.0.0.1:5480] [--cert cert.pem --key key.pem]
dbserver profile DIR NAME                                  the first administrator; system stopped
dbserver admin ADDRESS --as NAME [--ca ca.pem] COMMAND     profiles, databases, stop
```

It opens a system in the shape its directory records, and makes a missing one single, as the
`sql` shell does. Passwords are read from standard input, never from the command line. The
administrator's `stop` waits up to 10 s for open transactions and stops the system cleanly.
Ctrl+C ends the process at once, which loses no acknowledged commit, since each is synced
first.

## 4. The protocol

`docs/client-implementors/sql-protocol.md` (step 3) is the full reference. Integers are little-endian, as in
`db::wire`.

```text
[length u32] [kind u8] [request u32] [transaction u32] [body]
```

`length` counts what follows it. `text` and `bytes` are a `u32` length and their bytes.

| From the client | Body | Answer |
| --- | --- | --- |
| `Hello` | `DBSQ`, version `u16`, client's name | `Welcome` (the server's limits) |
| `Login` | profile, password | `Ok` |
| `Ping` | | `Ok` |
| `Begin` | database | `Began` |
| `Execute` | SQL, parameters, `window u32`, `timeout_ms u32` | `Columns`, `Rows`..., then `Done` or `Paused` |
| `Fetch` | the `Execute`'s request, `window` | `Rows`..., then `Done` or `Paused` |
| `Discard` | an `Execute`'s or an `Upload`'s request | `Ok` |
| `Upload`, then `Data`..., then `Finish` | database; bytes | `More`..., then `Uploaded`, with a length `u64` (section 7) |
| `Read` | a reference, offset `u64`, length `u32` | `Data` (section 7) |
| `Commit` | flags: 1, only if no statement failed | `Committed` (the log index) |
| `Rollback` | | `Ok` |
| `Resume` | | as `Commit`, for one in doubt |
| `Batch` | parts: `Begin`, `Execute`..., `Commit` or `Rollback` | each part's answer, in order |
| `Cancel` | an `Execute`'s or a `Batch`'s request | none; the request it names answers |
| `CreateDatabase`, `PutProfile`, `DropProfile`, `ListProfiles`, `Stop` | | administrators only |

Any of them can be answered `Error`. Two messages come unasked, as request 0: `Ended` (the
server ended a transaction) and `Goodbye` (it is closing the connection).

- **Version**: one, checked by `Hello` and refused if another. Nothing is negotiated, since no
  compatibility is kept.
- **Numbers**: a request's number must not be one still waiting. Transactions' numbers must
  rise, so a late request can never reach a newer transaction.
- **Order**: requests of one transaction run in the order sent; those of different
  transactions in no order. So requests can be sent without waiting for the answers before them.
- **Values**: a tag, then the content: NULL, INTEGER (`i64`), REAL (its bits), TEXT, BLOB,
  FALSE, TRUE; a parameter can also be an upload, and a result a reference (section 7). Types are
  strict in this dialect, so a JavaScript library must choose between INTEGER and REAL for a
  number, and read an `i64` as a `BigInt`.
- **Windows**: `window` is how many bytes of rows to send before `Paused`; 0 is all of them. A
  client reading one result slowly therefore holds up no other transaction.
- **Frames**: rows come in frames of about 64 KiB, so that results interleave. A frame is at
  most 64 MiB, and 4 KiB before login; a row that would not fit in one is `ResultTooLong`.

**`Error`** holds a code, a text, a span where the statement has one, named details (`table`,
`index`, `column`, the types found), and two flags: **ended**, the transaction is over; and
**retry**, the same transaction run again from `Begin` may succeed.

| Codes | What |
| --- | --- |
| 1xx | The connection: a malformed frame, the version, a number misused |
| 2xx | Access: a failed login, not allowed |
| 3xx | The statement: one code for each `sql::Error` variant, `NameError` and `ParameterError`, and each `tables::Error` a statement can give |
| 4xx | The commit (section 6) |
| 5xx | Limits: cancelled, timed out, too much memory, a result too long, closing, too many transactions |
| 6xx | The server: unavailable, internal |

### Batches

```text
Batch r1 t1                                                          one frame, one request
  Begin   "shop"
  Execute UPDATE stock SET n = n - 1 WHERE id = ?      with 7
  Execute INSERT INTO orders (id, item) VALUES (?, ?)  with 90, 7
  Commit
                                       <--    Began, Done (1 row), Done (1 row), Committed
```

A part is a message's kind and the body it has when sent alone.

- **`Begin` can only be the first part, and `Commit` or `Rollback` only the last.** Each can be left
  out: a batch can run in a transaction already open, and can leave its own open.
- **It stops at the first part that fails**, and runs none after it. So it never commits after a
  failure. The client gets the answers of the parts that ran, then an `Error` that says which part.
- **A failure leaves the transaction open**, with what the earlier parts did, whether or not the batch
  began it (18). The client mends it and goes on, or sends `Rollback`. Only a write that failed part way,
  or the commit itself failing, ends it, with **ended** set.
- **A batch refused before it runs** (its syntax, a misplaced part, not allowed) still uses up the
  number of the transaction it would have begun.
- **Each statement's `timeout_ms` is its own**, and its time starts with its part.
- **Every text is parsed before the first part runs**, so a mistake in the syntax of any of them
  changes nothing.
- **The answers are sent when the batch has ended.** Its results are whole in memory anyway, and a
  client that reads slowly then delays no commit. So its `window` is 0.
- **After a `Conflict`**, a batch with its own `Begin` and `Commit` can be sent again as it is, under a
  new transaction number.
- **Limits**: 1,000 parts, in a frame of 64 MiB. Its results count together against the transaction's.
  References (section 7) are refused in a batch that ends its transaction, since they end with it.

## 5. Connections and threads

```text
            reader thread --> session --> worker of t1 --> db::sql on its Tx
socket <-->                          \--> worker of t2 --> db::sql on its Tx
            writer thread <-- outgoing queue <-- both workers, and the session
```

- **The reader** decodes frames and hands each to its transaction's queue. It never runs SQL
  and never waits for a queue: past 64 requests waiting, a transaction's next is refused. So
  `Cancel` always gets through.
- **A worker** owns its `Tx` from `Begin` to the end, and its results not yet fetched. Workers
  come from a pool of threads that are kept: starting one took 84 us at the median and 32 ms at
  the 99th percentile, against 36 us for a transaction with a point query (run). Their stack is
  2 MiB; the `depth` tests hold the deepest statement to 1 MiB.
- **The writer** alone writes to the socket. A worker waits while more than 1 MiB is queued,
  which slows only the transactions sending. The session's own answers do not wait; past 4 MiB
  queued, the connection is closed.
- **TLS**: the reader takes bytes from the socket first, then the lock, and decrypts. The
  writer encrypts under the lock into a buffer, lets go, and sends. What TLS itself wants to
  send (an alert, say) goes through the writer too, so records leave in order.
- **Ending a read**: the socket has a 250 ms read timeout, used by `peek` alone; after each the
  reader looks at the connection's closing flag. Every read goes this way, the TLS handshake's
  too, which is how the login limit is kept.
- **A client that stops reading**: a write that waits 30 s ends the connection. After a
  timeout the socket is not used again.
- **A lost connection** stops its running statements and drops its transactions, which rolls
  them back. A commit already started runs to its end.
- **A panic** in a worker is caught, answered 6xx, and ends that transaction alone.

| Limit | Default |
| --- | --- |
| Connections; open transactions on one; on the server | 256; 32; 64 |
| Login after connecting | 10 s |
| A transaction with no request | 5 minutes, then `Ended` |
| A connection with no frame and nothing running | 10 minutes |
| A statement's time; the rows it holds in memory | none, but `timeout_ms`; 128 MiB |
| A transaction's results held | 64 MiB |
| Uploads: at once on one connection; bytes ahead of `More`; length | 4; 1 MiB; 16 GiB |

At 64 transactions the memory that is counted can reach about 21 GiB. Each can have 64 MiB of tree
edits, 64 MiB of results not fetched, 128 MiB of rows held by a statement, 64 MiB of tables held by a
join, and a 16 MiB block cache. What `tables` copies for a large write, an index build or `ANALYZE` is
not counted. Past the cap `Begin` is refused at once, with **retry**.

### Stopping a statement

Every `Execute` and every `Batch` gets a `StopFlag` of its own when the reader takes it in, and the
session keeps the flag until the request is answered. The worker runs the statement with it
(`sql::execute_with`).

| What | Who sets the flag | The client gets |
| --- | --- | --- |
| `Cancel` | the reader, at once | `Cancelled` |
| `timeout_ms` has passed since the statement started | the reader, which looks at least every 250 ms | `TimedOut` |
| The connection is lost, or closed by a limit | the session | nothing |
| The administrator's `stop`, after its 10 s | the server | `Closing`, then `Goodbye` |
| More rows in memory than the limit | the statement itself | `TooMuchMemory` |
| A result past what is left of the transaction's 64 MiB | the statement itself | `ResultTooLong` |

- **A query that is stopped** leaves its transaction as it was, and the client can go on with it.
- **A write that fails part way ends its transaction**, whether it was stopped or a block could not be
  read (`Tx::is_ended`): **ended** is set, and the worker drops it. Requests still waiting for that
  transaction, a `Commit` among them, are each answered `NoTransaction`.
- **A request still waiting can be cancelled.** It stops at its first check, when its turn comes.
- **A batch has one flag for all its parts.** Found set between two parts, or just before the commit, it
  fails the part that would have come next, as any failure does. A commit that has started gives its
  real outcome.
- **A `Cancel` that comes too late** does nothing, since the request's flag has gone with its answer.
- **What cannot be stopped** is in `docs/sql-stop-plan.md`, section 7.

## 6. Commit

| `Tx::commit` gives | The client gets | Retry |
| --- | --- | --- |
| `Ok(head)` | `Committed` | |
| `Rejected`, a serialization failure, `Stale` or `BaseTooOld` | `Conflict`, with the table | yes |
| `Rejected`, a constraint | `UniqueViolation`, with the table and the index | no |
| `Rejected`, anything else | `CommitRefused` | no |
| `InDoubt`, and again after one `resume` | `InDoubt` | **no**: it may be committed |
| `Partition` | `Unavailable`: nothing was committed | yes |
| `Tree` and the model's other errors | `CommitFailed`: nothing was committed | no |

- An `INSERT` that could not lease row ids (`LeaseInDoubt`) is a 3xx error with neither flag: the
  transaction goes on, and the statement can be sent again.
- Every answer to a `Commit` ends the transaction. For a rejection, **retry** is what
  `tables::worth_another_attempt` says.
- **The server never runs a transaction again**: only the client knows what it did between
  statements. A language library can offer a loop on the **retry** flag.
- **In doubt**: the server keeps the `PendingCommit` for the connection, under the
  transaction's number, and `Resume` asks again until there is an answer. After a rejection it
  is dropped, since it must never be resumed again.
- **A connection lost during a commit** leaves the client not knowing, as with most databases.
  The protocol document gives the remedy: write a row with an id of the client's own in the
  same transaction, and look for it after reconnecting.
- **The flag "only if no statement failed"** rolls back instead, and answers
  `StatementFailed`.
- **A `Commit` in a batch** has the same outcomes.

## 7. Large values

A BLOB can be larger than the memory of the client and of the server.

```text
Upload  r7 "shop"                      -->                no transaction open
Data    r7, 1 MiB; Data r7, 1 MiB ...  -->                written to disk as it comes
                                       <--  More r7       room for more
Finish  r7                             -->
                                       <--  Uploaded r7, 4294967296 bytes
Begin   t3 "shop"; Execute t3 INSERT INTO files VALUES (?, ?)  with 'a.iso' and upload r7
Commit  t3                             -->                a second or so: no byte is copied
```

**Storing.**

- **An upload needs no transaction.** Its bytes go to a tree of its own, which the statement
  then adopts by pointing the row's value at the stored blocks. So a slow upload holds no
  transaction open, and cannot fail its commit for being out of date (a base older than an hour
  can). A transaction run again after a `Conflict` uses the same upload, with nothing sent twice.
- **An upload is a parameter**, for as long as its connection lives: a whole value of a `VALUES`
  row or of a `SET`, into a BLOB column that no index names. Anywhere else it is refused, since
  the value would have to be in memory. One upload can fill several rows, all in the database it
  was made for: its blocks are shaped by that partition's caps.
- **Flow control**: a client may send 1 MiB ahead of the last `More`. The reader never waits, and
  the other transactions of the connection go on.
- **Rolled back or never used**, an upload is invisible. Its blocks stay on disk, as a rejected
  commit's do, until something reclaims space; whatever does must spare an upload not yet used.

**Reading.**

- `Execute` has a flag, **references**. With it, a query on one table gives a reference and a
  length (`u64`) in place of each large value of a plain BLOB column in its result, and `Read`
  gives any part of it while the transaction is open.
- Without the flag, in a join, a subquery or a compound, and where the statement does more with
  the column (a function, a sort key, a `WHERE`, `DISTINCT`, a grouping), the value is loaded
  whole if it is under 64 MiB, and `ResultTooLong` if not.
- A reference reads the row as it is in the transaction. After the transaction changes the row,
  it is refused.

**What it costs**, for 4 GiB on the development PC (run, with a prototype): the whole system, the
upload and the commit peaked at 298 MiB of memory; adopting it took 0.5 to 0.7 s and the commit
0.5 s, or 1.4 s where another commit had come first. Other commits to the database wait that
long. A merge may take 30 s at most, and one that takes longer is sent again until the commit
ends **in doubt**, where `Resume` would meet the same end. Some 60 GiB would reach that (worked
out, not run), so an upload is at most 16 GiB until step 6's gate sets the number. The limit also
bounds the disk an abandoned upload leaves behind.

An upload counts as an open transaction against the server's 64, and 4 may run on one
connection. One with no data for 5 minutes is ended.

**Indexes.** Nothing that reads an index's values may meet a huge one: `tables` loads an indexed
value whole, in an insert's and a build's comparisons, in `ANALYZE` and in the merge, which the
server's own limit does not reach. So an index holds no value over 64 MiB. An upload into an
indexed column is refused, and so is an index on a column that already holds a longer value, both
from the length alone. A build that merges beside such a value, stored meanwhile by another
client, is rejected as a serialization failure, and refused by the first rule when run again.

## 8. Profiles

They are rows in a partition named `_server`, which `Begin` and `CreateDatabase` refuse for
every profile, administrators included:

```sql
CREATE TABLE profiles (name TEXT PRIMARY KEY, salt BLOB NOT NULL,
  iterations INTEGER NOT NULL, hash BLOB NOT NULL,
  admin BOOLEAN NOT NULL, enabled BOOLEAN NOT NULL)
```

- **Passwords** are kept as PBKDF2-HMAC-SHA256 of 600,000 iterations and a 16-byte random
  salt, the count in the row so that it can rise. An unknown name is hashed too, and answered
  as a wrong password is. At most 4 hashes run at once, so that logins cannot starve queries.
- **The password crosses the wire inside TLS.** A listener off the loopback address is refused
  without `--cert` and `--key`. A client sends `Login` only after `Welcome`, so one that speaks
  plain text to a TLS port fails before it gives its password away.
- **Changes apply at the next `Begin`.** Each login and `Begin` reads the partition's head, and
  the rows again only if it moved. Open transactions run to their end.
- **Several servers** on one cluster will share profiles with nothing more to build.

## 9. Permission groups, later

Not built here. What this plan leaves ready:

- **One check.** Every request becomes an `Action` (`Begin(database)`, `Upload(database)`,
  `Execute(statement)`,
  `CreateDatabase`, `Administer`) and passes `Profile::allows(&Action)` before anything runs, a
  batch as the actions of all its parts.
  In this plan it refuses the reserved partition, and `Administer` without `admin`.
- **The store.** Groups, their members and their rules are new tables of `_server`; `profiles`
  does not change.
- **Tables.** `db::sql` finds every table, index and system table through `names.rs`, while it
  binds and before the planner rewrites anything. A check there sees each table a statement
  names, also one the plan then drops. It would come in through `execute_with`'s `Limits`
  (section 10). A lookup does not know whether its table is read, written or altered, so each
  statement's planning function has to say.

For that plan to settle: whether deny wins over allow, what no rule means, and what system
tables, `EXPLAIN` and the error for a missing table may show of tables a profile cannot read.

## 10. Changes below the server

1. **`sql::execute_with(tx, prepared, params, &Limits)`**, with a flag that stops the statement and
   limits on its memory and its result: `docs/sql-stop-plan.md`, built. A
   result past its limit is `Stopped(ResultTooLong)` there, and `ResultTooLong` to the client.
2. **`tables::Table::index_by_id(id)`**. A `Rejection` gives ids, and an index's id is private.
   The worker finds the table on a view of the head by `Table::id()`, reading each table's
   schema, on this path alone; one dropped meanwhile goes unnamed.
3. **`LocalConfig::of_shape(shape)`**, moved from the `sql` shell's `config_of`.
4. The refusals of `COMMIT` and `ROLLBACK` reworded to name no Rust call, and the three files
   that pin them (`explain`, `pipeline` and `refused/statements.sqltest`).
5. **For large values**, the first two tried in a scratch copy:
   - `BTree::clone_record_as(from, source, key)`: `clone_record` with the source under another key.
   - `magoi::Partition::upload()`, a tree written apart (`append`, `finish`), and `Tx::adopt(key,
     &uploaded)`, which refuses an upload of another partition.
   - `tables::Value::Stored`, a BLOB whose bytes are not in memory, boxed so that `Value` keeps its
     size. `insert_rows` and `update_rows` adopt it, and refuse it for a column an index names,
     before any edit. It is a new variant of a public enum, so every exhaustive `match` on a
     `Value` in `db` is a compile error until it says what it does.
   - In `tables`, reads that give a reference for chosen columns (`Table::choose`), `Tx::open_stored`
     to read one, the most length a read loads, and the index rule above, the last two refused from
     the record's length in one place, `store::Shape::load`.
   - In `db::sql`, the rule that an upload is only ever stored, and references. One place decides
     a reference: `name_one` (`plan/block.rs`), which already works out the columns a block names. It
     takes a column by reference where the statement's outermost block reads one table, has no
     `DISTINCT`, grouping or compound, and names the column in plain items alone. So a `Stored`
     reaches no sort key, held table, subquery or `INSERT ... SELECT`, and needs no form of its own.
   - `Bound` stays at 64 bytes (`tests/subqueries.rs` asserts it) and `depth` is run on 448 KiB.

## 11. Tests

On real sockets and `LocalConfig::single()` with syncing off, in the server's crate.

- **Protocol**: every message there and back; the vectors; every frame cut at each byte,
  lengths that lie, random bytes: refused, with no panic and no large allocation.
- **Interleaving**: a statement in `t2` that only `Cancel` ends while `t1` commits; the order
  within a transaction; `Begin` to `Commit` sent without waiting, with a
  failed statement, with the flag and without; two large results at once, one
  never fetched.
- **Batches**: each of the four shapes (with and without `Begin`, with and without an end); a failure
  at the first, a middle and the last statement, in a transaction of its own and in one already open,
  and what each leaves; a syntax error in the last part, with nothing run; each misplaced part
  refused; a `Conflict`, then the same batch again; a client that reads slowly, while another commits.
- **Stopping**: each row of section 5's table; a request cancelled while it waits, while it runs and
  after its answer; a batch cancelled between two parts and before its commit; a query stopped and the
  transaction then committed; a write stopped, with two more requests waiting.
- **Commits**: each row of section 6 a client can cause, its names and its flags. The mapping
  of the others (`InDoubt`, `Unavailable`, `CommitFailed`) tested as a function.
- **Endings**: a connection dropped idle, in a statement and in a commit; each limit of
  section 5; a client that never reads; `Stop` with work open; a kill and a restart.
- **Profiles**: a wrong password, an unknown name, one disabled while connected, two profiles
  at once, `_server` refused to all, each administrator's request refused to others.
- **Large values**: 512 MiB uploaded and read back, with the process's memory checked; two at once
  beside a transaction that commits; one used in two rows, and again after a `Conflict`; a client
  that sends past its credit; a connection dropped part way; a reference after its row changed;
  each refusal of section 7; an upload used in another database. In `db`, on the simulator: an
  upload adopted, then a power loss; an index built beside a long value, in either order.
- **TLS**: data both ways at once for longer than the 64 KiB buffer; a certificate the client
  does not trust; plain text to a TLS port, with no `Login` sent.
- **Soak**: 16 clients moving amounts between rows, running again on **retry**, connections cut
  at random: the total never changes.
- **In `db`**: `depth` on 448 KiB. Stopping a statement is tested by `docs/sql-stop-plan.md`.

**Deliberate breaks**, each seen to fail a named test: the lock held across a socket write;
transactions' numbers reused; `_server` allowed; **retry** set on a constraint; a dropped
connection's statement left running; the flag on `Commit` ignored; a batch's `Commit` run after a
failed part; one flag for two requests; a deadline counted from the request's arrival; an upload's
credit not counted; a large value loaded before its length is looked at; an upload of another
partition adopted.

## 12. Build order

Each step ends with `cargo test`, `cargo clippy --all-targets -- -D warnings`, `cargo fmt
--check` (the first two also with `-p dbserver`) and a report. No step makes a commit.

1. **The crate and its dependencies.** `stream.rs`, plain and TLS, echoing data both ways.
   - The socket checks of section 15, run on the laptop server.
   - *Gate, yours:* the dependency tree, what it needs to build on the PC and the laptop server,
     and whether the root's `cargo test` still works offline. If not, the crate gets a workspace
     and a lock file of its own.
2. **The changes in `db`** (section 10, items 2 to 4), with their tests and the client guide.
   `docs/sql-stop-plan.md`, which step 4 needs, is built.
3. **The protocol**: `protocol.rs`, `docs/client-implementors/sql-protocol.md`, the vectors.
4. **Transactions over plain TCP**: sessions, workers, commits, batches, stopping, the Rust client.
5. **Profiles and the administrator's requests.**
6. **Large values below the server** (section 10, item 5), with their tests, the client guide and
   the rules files.
   - *Gate, yours:* 4 GiB and 16 GiB on the laptop server: the commit's time, what other commits
     wait, and the memory; and the longest upload allowed.
7. **Large values in the server** (section 7): the messages, uploads and references.
8. **Limits, endings and the soak.**
9. **Measuring on the laptop server**: a point query and a one-row commit, in process and
   through the server, by 1, 8 and 32 clients, plain and TLS; and 100 one-row inserts as a batch.
   - *Gate, yours:* whether any default moves.
10. **Documentation and tidy-up.**

## 13. Documentation

- `docs/client-implementors/sql-protocol.md`, new. `docs/operations.md`: running the server, certificates,
  profiles, stopping it for a backup.
- `docs/client/`: section 10's calls and errors in `sql.md`, `tables.md` and `introduction.md`.
- `.claude/rules/`: `server.md`, new; `sql.md`, `tables.md`, `magoi.md`, `btree.md` and
  `sqltest.md` for section 10. `docs/client/tables.md` says a large value is written from bytes in
  memory, which is then no longer so.
- `AGENTS.md`: `server.md`'s line, the dependency rule's exception, the commands and this plan's
  entry. `docs/remaining_work.md`: its entries for this plan.

## 14. Later

Entered in `docs/remaining_work.md`, section 5, "The SQL server".

- **Joining a remote cluster**, once its services have sockets: a public way to make a `Magoi`
  over another connector. The server does not change.
- **Permission groups** (section 9), and a profile changing its own password.
- **Language libraries**, and the `sql` shell as a client of a server.
- **Asking after a commit whose connection was lost**, by a token the client chose.
- **Rows sent as they are read**, in place of a whole result in memory.
- **Large values, further**: TEXT, whose bytes would be checked as UTF-8 as they come; an upload
  taken up again after a lost connection; larger leaves for them (a 4 GiB value is about a million
  of 4 KiB); `INSERT ... SELECT` of one without loading it; references from a join (assumption
  16); an index on a value's first bytes (15).
- **Statements prepared on the server.** Planning needs the parameters' values, so it would
  save the parse alone.
- **Listing databases**, which the system cannot do yet.
- **One statement with many sets of parameters**, in place of a part for each. Parsing the text again
  is about 3% of an insert's time (run).
- **The assumptions' other choices** that could be added to what is built: SCRAM (5), a
  transaction of one statement, or a batch, run again by the server (7 and 21), a list of databases
  for each profile (12).

## 15. What I checked

**Read:** `sql.rs`, `error.rs`, `result.rs`, `names.rs` and the reads of `exec.rs`; `magoi`'s
pool, `local.rs` and errors; `tables`' errors, commit and `Rejection`; the `sql` and `admin`
binaries; `transport.rs`, `wire.rs`; the client guide on transactions; `docs/operations.md`.

**Run** on the development PC (Windows 11, Rust 1.100, release, single shape):

| What | Result |
| --- | --- |
| `Tx`, `View`, `Prepared`, `ResultSet`, `sql::Error` are `Send`; `Db`, `Magoi` also `Sync` | compiles |
| A `Tx` run on another thread, then committed | works |
| A second commit of one unique key, from one head | `Rejection::Constraint`, by ids |
| `begin`; with a point query; a one-row insert and commit | 2.6 us; 36 us; 763 us (medians) |
| A round trip of 100 bytes on loopback | 17.5 us |
| A blocked `read` whose socket another thread shuts down, the peer still open | ended after 120 s, twice |
| `read` with a 5 ms timeout | failed with OS error 997 in 2 runs of 4, each 20 s |
| `peek` with a 5 ms timeout, then `read` | 7,441 messages over two runs, none lost |
| A write to a client that never reads, 500 ms timeout | ended after 517 ms |
| Section 8's table made, written and read | works |
| 4 GiB appended to one record, committed off the head, read back | 36 s, 2.0 s, 27 s; the same bytes; 291 MiB of memory at the peak |
| The prototype: 4 GiB uploaded with no transaction, adopted under two keys, restarted | both the same bytes, 4.2 GB on disk in all; a transaction rolled back left nothing |
| Statements on a row with a 300 MiB value | loaded only where the column is named |
| 1, 10, 100 and 1,000 one-row inserts in one transaction, with its commit | 0.75, 0.88, 2.4 and 22 ms (medians of 40) |
| 100 one-row inserts, a transaction each | 93 ms |
| A table made, filled, indexed and read in one transaction | works |
| Two statements in one text; `BEGIN` | neither parses |

**From documentation:** PostgreSQL's protocol has one transaction block for a session (most of
the page read), and OWASP gives 600,000 iterations for PBKDF2-HMAC-SHA256. Of `rustls` 0.23.48
and `ring` 0.17.14, neither built: the features, the providers, `&mut self`, the 64 KiB buffer,
PBKDF2 and secure random bytes.

**Not checked:** what `ring` needs to build on either machine, and whether the workspace still
builds offline (step 1); any of the socket behaviour on Linux; memory at 64 transactions, which is
worked out from the settings; batches and stopping over a socket; a power loss between an upload and
its commit; `tables`' part of section 10's item 5, and a value over 4 GiB.

## Assumptions

**Decided by you, 3 December 2026:** the SQL server alone, with no networking between nodes;
`rustls` allowed as a dependency; profiles kept in the database.

**The first twelve confirmed by you as written**, 3 December 2026, each with its other choice:

1. **A protocol of our own.** *Other choice:* PostgreSQL's, whose drivers exist, but which has
   one transaction at a time on a connection.
2. **The server in a crate of its own**, so that `db` keeps no dependencies. *Other choice:* a
   module of `db`.
3. **`ring` behind `rustls`.** *Other choice:* `aws-lc-rs`, its default, which needs CMake.
4. **No unencrypted listener but on loopback.** *Other choice:* a flag that allows one.
5. **The password sent inside TLS.** *Other choice:* SCRAM as well, so that the server never
   sees it; more for each language library to build.
6. **Each `Begin` names its database.** *Other choice:* one for the connection, at login.
7. **The server never runs a transaction again.** *Other choice:* it does for a transaction of
   one statement, where that is safe.
8. **A thread for each open transaction, 64 at most.** *Other choice:* fewer threads shared by
   more transactions, where slow statements and commits hold up the others.
9. **Results whole in memory, 64 MiB a transaction.** *Other choice:* rows sent as they are
   read, a larger change to the executor.
10. **A commit whose connection is lost stays unknown to the client.** *Other choice:* section
    14's token, kept in the server's memory for some minutes.
11. **A disabled profile's open transactions run to their end.** *Other choice:* its connections
    are closed at once.
12. **Administrators are a flag until there are groups**, and every other profile can use every
    database. *Other choice:* a list of databases for each profile now.

**Added with section 7, and confirmed by you as written**, 3 December 2026:

13. **An upload goes ahead of its transaction**, which then adopts it. *Other choice:* inside the
    transaction, as I first described it: one mechanism fewer, but it is held open for the whole
    upload, and a conflict means sending the file again.
14. **BLOB columns alone.** *Other choice:* TEXT too.
15. **No index over a value of more than 64 MiB**, and no upload into an indexed column, since a
    comparison reads the value whole. *Other choice:* an index on a value's first bytes.
16. **References only when the client asks, from a query on one table.** A plain `SELECT` gives
    values as today. *Other choice:* joins too.

**Added with batches and stopping**, 4 December 2026. You confirmed five as written the same day and
decided 18 otherwise:

17. **A batch is a list of messages.** *Other choice:* one SQL text, `BEGIN; ...; COMMIT`, which the
    grammar would have to take, with parameters numbered across its statements.
18. **A batch stops at its first failure and leaves its transaction open (decided)**, as SQLite 3.50.4
    does with a script (run). *As first written:* a transaction the batch began was rolled back.
19. **A batch's answers are sent when it has ended.** *Other choice:* as each part ends, which shows the
    first rows sooner, but a client that reads slowly then delays the commit.
20. **`Commit` keeps its flag, "only if no statement failed"**, for requests sent without waiting.
    *Other choice:* it goes, since a batch does the same.
21. **The server does not run a batch again after a conflict**, as it runs no transaction again (7).
    *Other choice:* it does, up to a number the client gives. For a batch that begins and commits its
    own transaction that is safe, since the client does nothing between its parts.
22. **A statement may hold 128 MiB of rows in memory**, a setting of the server. *Other choice:* no limit
    unless the operator sets one.

## Implementation notes

Begun on 4 December 2026.

### Step 1: the crate, its dependencies and `stream.rs`

**Gate 1, your decision (4 December 2026): go on** with `rustls` and `ring`, `server/` in a workspace of its
own.

- **The dependency tree**: `rustls` 0.23.48 and `ring` 0.17.14, and under them `rustls-webpki`,
  `rustls-pki-types`, `untrusted`, `subtle`, `zeroize`, `once_cell`, `cfg-if` and `getrandom` (on Linux `libc`
  too); `cc`, `find-msvc-tools` and `shlex` to build `ring`. `rustls-pki-types` reads PEM files, so nothing else
  is needed for certificates.
- **To build**: Visual Studio's C tools on the PC, a C compiler (`gcc`) on the laptop server. No CMake, no NASM.
- **Offline**: with `server/` a member of the root's workspace, an empty cargo cache and `--offline`, the root did
  not build at all (`no matching package named ring found`), though not a default member. So the plan's fallback
  was taken: **`server/` has a workspace and a lock file of its own**, and the root builds offline from an empty
  cache (run on the laptop server). Its tests run from its folder (`cargo test` in `server/`), not with
  `-p dbserver`.

Section 15's socket checks (`server/tests/sockets.rs`), on both machines:

| What | Laptop server (Linux) | Development PC (Windows) |
| --- | --- | --- |
| A blocked `read` whose socket another thread shuts down | ended at once | ended after 120 s |
| `read` with a 5 ms timeout, 2 runs of 20 s | none failed | none failed this time |
| `peek` with a 5 ms timeout, then `read` | none of 8,426 lost | none of 3,816 lost |
| A write to a client that never reads, 500 ms timeout | ended after 1.5 s | ended after 507 ms |
| A round trip of 100 bytes | 22.3 us | 22.6 us |

On Linux a write's timeout starts again each time the peer's buffer takes a little more, hence the 1.5 s.

### Step 2: the small changes in `db`

`Table::index_by_id`, `LocalConfig::of_shape` (its registry empty, as `single`'s and `default`'s are, since
`magoi` names no model) and the two refusals, `COMMIT: whoever began the transaction commits it, and no statement
does` and `ROLLBACK`'s alike. `ResultSet::into_rows` is public too, so that a result is not held twice.

### Step 3: the protocol

`protocol.rs` (the messages), `protocol/code.rs`, `protocol/codec.rs`, `docs/client-implementors/sql-protocol.md` and `vectors/`.

- `More` carries how many bytes have been taken, so that "1 MiB ahead of the last `More`" has one meaning.
- **A frame from a client holds a million values at the most**: a NULL takes a byte there and 32 in memory.

### Steps 4 and 5: transactions, profiles and the administrator's requests

Besides the files of section 3: `outgoing.rs` (the queue to the writer), `pool.rs` (the kept threads) and
`failures.rs` (errors of the layers below as codes).

- **The 4 MiB past which a connection is closed count the session's own answers alone.** A worker's one frame can
  be longer than that.
- **Requests that wait for a transaction are limited in bytes too**, 64 MiB, beside the 64 of them.
- **A request that is no transaction's** (an administrator's, `Resume`) runs on a thread of the pool, 16 at once on
  the server, since the reader may not wait.
- **A `Cancel` also stops a result being sent**, between two frames.
- **A `Resume` that is refused keeps its commit in doubt**, and never has **retry** set, which would have a client run a
  commit twice (found by the last review).
- **`ended` is set on a `Begin` that fails too**: no transaction of that number is open.
- The tests make `ring` with optimisation (`profile.dev`): 600,000 rounds took 3 s without.

Deliberate breaks, each seen to fail the test named:

| Break | Fails, in `server/src` |
| --- | --- |
| The lock held across a socket write | `stream::tests::data_goes_both_ways_at_once` |
| Transactions' numbers reused | `tests::transactions::numbers_misused_close_the_connection` |
| **retry** set on a constraint | `tests::commits::a_unique_key_two_commits_take_is_named_and_not_worth_another_attempt` |
| A dropped connection's statement left running | `tests::stopping::a_lost_connection_stops_its_statements` |
| The flag on `Commit` ignored | `tests::transactions::a_commit_only_if_no_statement_failed` |
| A batch's `Commit` run after a failed part | `tests::batches::a_batch_stops_at_its_first_failure_and_leaves_its_transaction_open` |
| One flag for two requests | `tests::stopping::a_request_is_cancelled_while_it_runs_while_it_waits_and_after_its_answer` |
| A transaction's place given back after its answer | `tests::transactions::a_connection_has_its_transactions_and_the_server_its_own` |
| `_server` allowed | `tests::profiles::the_reserved_partition_is_refused_to_all` |
| An administrator's request allowed to all | `tests::profiles::administrators_requests_are_refused_to_others` |
| The profiles read once | `tests::profiles::a_change_applies_at_the_next_begin` |

### Step 6: large values below the server

**Gate 6, your decision (4 December 2026): no limit on an upload's length**, with nothing more to measure. `Limits::upload`
stays as a setting, no limit unless an operator gives one. Measured on the laptop server through the server
(`server/tests/large_values.rs`), one value stored in a row beside a client that commits all the while:

| | 4 GiB | 16 GiB |
| --- | --- | --- |
| Uploaded, with no transaction open | 92 s | 372 s |
| The `INSERT` that stores it; its commit | 1.5 s; 2.0 s | 13 s; 5.5 s |
| The other client's commits: the median; the longest | 5.8 ms; 1.3 s | 6.6 ms; 4.9 s |
| The server's peak memory: after the upload; after the commits | 151 MiB; 591 MiB | 166 MiB; 914 MiB |
| Read back in parts | 113 s | 483 s |

No commit ended in doubt. The `INSERT` of 16 GiB is slower for its length than 4 GiB's since its leaves' places, some
4 million, are more than the transaction's tree holds in memory.

- **Where it departs from section 10**: the read that gives references is asked for on the statement
  (`Prepared::by_reference`), and `block::refer` decides it once the statement's query is planned, not `name_one`, which
  sits under every level of subqueries. `Table::choose`'s choice takes it (`Chosen::by_reference`).
- **A value too long for an index** has an error of its own, `TooLongToIndex`, beside `ValueTooLong` for a read.
- **An upload's tree has a budget of 8 MiB**, and takes whole leaves a MiB at a time.
- **`depth` on 448 KiB.** First built, a read's rows were wider by what was chosen, and "a keyed hold nested in its key's
  value" overflowed in 64 runs of 240, where `HEAD` overflowed in none. Boxed, it overflows in none of 240, and every
  shape but the known one in none of 60.
- The longest value an index holds is 8 KiB in `db`'s own tests, whose leaves are 16 bytes.

### Step 7: large values in the server

`uploads.rs`, and references in `worker.rs`, held by the number of their `Execute` and counted among its transaction's
results. 512 MiB uploaded and read back on the development PC: the server peaked at 148 MiB.

### Step 8: limits, endings and the soak

`tests/endings.rs` has a test for each limit of section 5 and each ending, `tests/soak.rs` the 16 clients: 60 s on the
laptop server made 73,146 transfers, ran 265,032 again and cut 1,928 connections, and the total never changed.

Running the tests over and over (48 times on the laptop server at the end, all passing) found two defects that a run or two
had not:

- **A connection closed by the server could lose its last answers**, a `Committed` among them, since a transaction gives
  its place back before it sends them. Its end now waits for every thread that has an answer to send (`Working`).
- **On Linux a write to a client that takes a little now and then outlasts its timeout.** The reader ends the socket, and
  a closing connection waits for its client no longer than a write may.

More deliberate breaks, with steps 4 to 8's code as it now is:

| Break | Fails |
| --- | --- |
| A deadline counted from the request's arrival | `tests::stopping::a_statement_runs_out_of_its_own_time` |
| An upload's credit not counted | `tests::large::a_client_sends_no_further_ahead_than_it_may` |
| A late piece of a failed upload closing the connection | the same |
| A reference read after its row changed | `tests::large::a_reference_gives_parts_of_its_value` |
| A panic that takes the connection with it | `tests::endings::a_panic_ends_its_transaction_alone` |
| A large value loaded before its length is looked at | in `db`, `tables::tests::stored::a_read_loads_no_value_longer_than_it_may` |
| An upload of another partition adopted | in `db`, `magoi::tests::uploads::an_upload_of_another_partition_is_refused` |
| A long value taken into an index | in `db`, `tables::tests::stored::an_index_holds_no_value_longer_than_it_may` |
| A long value met by an index's build in the merge, refused with no detail | in `db`, `tables::tests::stored::an_index_built_beside_a_long_value_is_refused_in_either_order` |
| A reference given for a column that an expression reads | in `db`, `sql::tests::stored::a_query_on_one_table_gives_large_values_by_reference` |
| A goodbye that overtakes the last answers | `tests::endings::a_server_stops_with_work_open` |
| A `Resume` refused that loses its commit | `tests::commits::a_commit_in_doubt_is_resumed_to_its_real_outcome` |
| An upload read by an expression | in `db`, `sql::tests::stored::an_upload_is_refused_in_an_expression` |

All of the plan's breaks were made again on the final code, and each fails its test. Two more failed none. An idle
transaction's queue left open until it is dropped loses only a request that comes in the microseconds between, which no test
hits. And a server that does not wait for its connections when it ends is held by a second wait, for whatever still holds its
system.

### Step 9: measured

**Gate 9, your decision (4 December 2026): every default stays.** On the laptop server (`server/tests/measure.rs`), in the
single shape, syncing, the server in the process that measures:

| | In process | Through the server, a batch | Three requests |
| --- | --- | --- | --- |
| A point query, 1 client | 12,786 a second | 936 | 754 |
| 8 clients | 47,924 | 22,785 | 16,035 |
| 32 clients | 48,227 | 22,818 | 18,485 |
| A one-row commit, 1 client | 182 | 192 | 250 |
| 8 clients | 194 | 212 | 228 |
| 32 clients | 210 | 207 | 229 |
| 100 one-row inserts in one transaction | 18.7 ms | 20.4 ms | 67 ms, one by one |

- With TLS a batched point query was 5% slower with 8 and 32 clients, and 3 requests 7 to 9%.
- **One client alone waits for the processors to wake up.** Its query took 1.1 to 1.6 ms, and 0.2 ms with the whole
  process pinned to one processor; on the development PC it took 0.1 ms, against 49 us in process.
- **A one-row commit is the disk's sync**, whoever asks for it. One line of each of two runs stalled (6 a second for one
  client in process, 11 for 32 clients through the server; the table has the other run's), and so does the disk alone:
  8 KiB written and synced over and over took some 80 ms each for 2 to 8 s at a time, in 6 of 99 windows of 2 s.

### Step 10: documentation

As section 13 has it. The operator's commands of `docs/operations.md`, section 10, were run as written on the laptop
server, and every snippet added to the client guide compiled and run from outside the crate.

### After a review (5 December 2026)

A review of the whole found seven defects, each reproduced before it was fixed, and each with a test that fails without its
fix:

| Defect | Test |
| --- | --- |
| An `Upload` refused, and the pieces sent with it closed the connection | `tests::large::an_upload_refused_leaves_its_connection_open` |
| A statement that ended well just as its time ran out stopped the batch's next part | `session::tests::a_parts_time_never_stops_the_next` |
| `Discard` of an upload that was ending left it there, its number taken | `tests::large::an_upload_is_let_go_of_as_it_ends` |
| A `Fetch` cancelled took the references given before with it | `tests::large::a_fetch_cancelled_keeps_the_references_given` |
| A server on `[::]` went on listening after its stop, on Windows | `tests::tls::a_listener_off_the_loopback_address_needs_encryption` |
| An upload or a reference as a key to search an index by found every row | in `db`, `tables::tests::stored::a_value_not_in_memory_is_not_compared` |
| A write stopped before its first edit ended the references to its rows | in `db`, `tables::tests::stored::a_write_stopped_before_its_edits_keeps_references` |

Smaller ones: a batch of one part is stopped no more than another once it has run, and lets go of what is held under its
number; an upload of nothing adopted onto no record notes no edit; a reference counts as what it takes in memory; failed
uploads are remembered up to a number; and `db`'s own tests gather 1 KiB of an upload, not 1 MiB, so that they reach its
leaves.

Left as they are: `Cancel` before login does nothing, since a client may cancel a login just refused; `dbserver` makes a
new system before it refuses an address that needs a certificate; and a reference to a column dropped in the same transaction still reads.
