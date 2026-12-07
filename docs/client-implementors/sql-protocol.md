# The SQL server's protocol

A technical document for implementors of clients, in any language: what a client and the server
`dbserver` send each other over TCP. How the server is run is in `docs/operations.md`; the SQL it
takes is in `docs/client/sql.md`; why it is made so is in `docs/sql-server-plan.md`. The reference in
code is `server/src/protocol.rs` and `server/src/protocol/`, and `server/src/client.rs` is a client.

`server/vectors/client.txt` and `server/vectors/server.txt` hold every message once, as a line that
says what it is and a line of its bytes in hexadecimal. A library is tested against them first.

## 1. A connection

```text
client                                        server
Hello r1, Login r2 "ann"               -->
                                       <--    Welcome r1, Ok r2
Begin    r3 t1 "shop"                  -->
Execute  r4 t1 UPDATE stock ...        -->
Commit   r5 t1                         -->
                                       <--    Began r3, Done r4 (1 row changed), Committed r5
```

1. Connect, and make the TLS handshake (TLS 1.3) if the server has a certificate. A server with none
   listens on the loopback address alone.
2. Send `Hello` and wait for `Welcome`. **Send the password only after it**: a client that speaks
   plain text to a TLS port fails here, before it has given the password away.
3. Send `Login`. After `LoginFailed` it can be sent again, within 10 s of connecting.
4. Send anything else.

There is one version, and nothing is negotiated: a server refuses another (`Version`).

Keep the sending half open until the last answer has come: a client that ends it is taken for gone,
and its transactions are rolled back.

## 2. Frames

```text
[length u32] [kind u8] [request u32] [transaction u32] [body]
```

Integers are little-endian. `length` counts what follows it: 9 at the least, and 64 MiB at the most
(4 KiB before login). In a body:

| Written | Is |
| --- | --- |
| `u8`, `u16`, `u32`, `u64` | A number |
| flag | A `u8`, 0 or 1 |
| bytes | A `u32` length, then as many bytes |
| text | Bytes that are UTF-8 |
| list of X | A `u32` count, then as many X |
| value | Section 4 |

A body ends where its message does: bytes left over are refused, as a cut one is.

**`request`** is the client's number for a request, and every answer to it carries it. It is not 0,
and not the number of a request still waiting for its last answer. Numbers can be used again after it.

**`transaction`** is the client's number for a transaction, 0 for a request of none. Each `Begin`
takes a higher one than the last, so that a late request can never reach a newer transaction.

**Order.** Requests of one transaction run in the order sent, and their answers come in that order;
those of different transactions in none. So requests can be sent without waiting for the answers
before them, 64 at the most waiting for one transaction: the next is refused, `TooManyRequests`, as is
one that comes when the bodies of those waiting hold a frame's worth of bytes (64 MiB) or more, a
request of no bytes among them. Requests of no transaction run beside all of it.

## 3. What a client sends

| Kind | Message | Body | Answer |
| --- | --- | --- | --- |
| 1 | `Hello` | the bytes `DBSQ`, version `u16` (1), client's name text | `Welcome` |
| 2 | `Login` | profile text, password text | `Ok` |
| 3 | `Ping` | | `Ok` |
| 4 | `Begin` | database text | `Began` |
| 5 | `Execute` | SQL text, references flag, window `u32`, timeout_ms `u32`, list of value, list of (name text, value) | `Columns` and `Rows`... if it is a query, then `Done` or `Paused` |
| 6 | `Fetch` | the `Execute`'s request `u32`, window `u32` | `Rows`..., then `Done` or `Paused` |
| 7 | `Discard` | the request `u32` of an `Execute`, or with transaction 0 of an `Upload` | `Ok` |
| 8 | `Upload` | database text | `More` now and then, then `Uploaded` (section 7) |
| 9 | `Data` | bytes | none: it has its `Upload`'s number |
| 10 | `Finish` | | none of its own: it has its `Upload`'s number |
| 11 | `Read` | reference `u64`, offset `u64`, length `u32` | `Data` (section 7) |
| 12 | `Commit` | flag: only if no statement failed | `Committed` |
| 13 | `Rollback` | | `Ok` |
| 14 | `Resume` | | `Committed`, as for `Commit` (section 6) |
| 15 | `Batch` | list of parts (section 5) | each part's answer, in order |
| 16 | `Cancel` | request `u32` | none: the request it names is answered |
| 32 | `CreateDatabase` | name text | `Ok` |
| 33 | `PutProfile` | name text, flag, the password text if that is 1, administrator flag, enabled flag | `Ok` |
| 34 | `DropProfile` | name text | `Ok` |
| 35 | `ListProfiles` | | `Profiles` |
| 36 | `Stop` | | `Ok`; a `Goodbye` follows once the server stops |

Those from 32 on are administrators'. Any request can be answered `Error` instead, which is then its
last answer. It can come after the first answers: a query stopped while its rows are sent has `Columns`,
some `Rows`, and then `Error`.

**`Execute`**

- **Parameters** are values for `?1`, `?2` and on (a bare `?` takes the next number), then values by
  name, with the name's prefix (`:a`). A frame holds a million values at the most.
- **`window`** is how many bytes of rows to send before `Paused`, a row at the least; 0 is all of them.
  The rest is held, and `Fetch` gives more of it: it names the `Execute`, and its answers carry its own
  number. So a client that reads a
  result slowly holds up no other transaction. An `Execute` or a `Batch` sent with that number again lets
  go of it, as `Discard` does.
- **`timeout_ms`** stops the statement after that long, 0 for never. The time starts with the
  statement, not with the request, and is looked at every 250 ms or so.
- **`Cancel`** stops it at any time, also while it waits for its turn. One that comes too late does
  nothing. A `Cancel`'s own number is passed over, and waits for nothing: the vectors send 0. An `Execute` or a `Fetch` stopped while its rows are sent lets go of the rows not sent. The
  references sent stay good, and `Discard` lets go of them.
- A transaction may hold 64 MiB of results not fetched yet. A longer one is `ResultTooLong`. References
  (section 7) take some of it until `Discard` lets go of them.

**`Commit`, `Rollback`.** A transaction left open with no request for 5 minutes is ended by the server.

## 4. Values

A tag `u8`, then the content.

| Tag | Value | Content |
| --- | --- | --- |
| 0 | NULL | |
| 1 | INTEGER | `i64` |
| 2 | REAL | an IEEE 754 double's bits, `u64` |
| 3 | TEXT | text |
| 4 | BLOB | bytes |
| 5 | FALSE | |
| 6 | TRUE | |
| 7 | an upload, a parameter alone | the `Upload`'s request `u32` |
| 8 | a reference, in a result alone | its number `u64`, the value's length `u64` |

**Types are strict**: an INTEGER is no REAL, and nothing converts by itself. A language with one kind
of number has to choose between the two tags, and one whose numbers are doubles has to read an `i64` as
something wider (JavaScript: a `BigInt`).

## 5. What the server sends

| Kind | Message | Body |
| --- | --- | --- |
| 128 | `Welcome` | version `u16`, the longest frame `u32`, transactions open at once `u32`, requests waiting for one `u32`, bytes of results held for one `u64`, bytes of an upload ahead of `More` `u32`, the longest upload `u64` (all ones: no limit) |
| 129 | `Ok` | |
| 130 | `Began` | |
| 131 | `Columns` | list of (name text, type `u8`: 0 for none, else the tag of its values, 5 for BOOLEAN) |
| 132 | `Rows` | rows `u32`, columns `u32`, then every value, row by row |
| 133 | `Done` | rows changed `u64` |
| 134 | `Paused` | |
| 135 | `More` | bytes of the upload taken so far `u64` |
| 136 | `Uploaded` | length `u64` |
| 137 | `Data` | bytes |
| 138 | `Committed` | the entry's index in the database's log `u64` |
| 139 | `Profiles` | list of (name text, administrator flag, enabled flag) |
| 140 | `Error` | a failure |
| 141 | `Ended` | a failure. Unasked, request 0: the server ended the transaction. |
| 142 | `Goodbye` | a failure. Unasked, request 0: the server closes the connection. |

**A failure** is a code `u16`, flags `u8`, a text for people, a flag and if it is 1 a span (start `u32`,
end `u32`), and a list of details, each a name text and a value text.

- **Flag 1, ended**: the transaction is over, or was never begun. Without it, it goes on: **a refused
  statement does not end its transaction**.
- **Flag 2, retry**: the same transaction, run again from `Begin`, may succeed; or, of an `Upload`, the upload.
- **The span** is the part of the statement's text the failure is about, in **bytes of UTF-8**. A
  language whose strings are UTF-16 has to convert it, or its carets land in the wrong place.
- **The details** are names a program can use: `table`, `index`, `column`, `name`, `found` (the types
  found, for `Type`) and `part` (a batch's, counted from 0).

### Batches

A batch is one request of up to 1,000 parts. A part is the kind `u8` of a `Begin`, `Execute`, `Commit`
or `Rollback`, and the body that message has when it is sent alone.

```text
Batch r1 t1
  Begin   "shop"
  Execute UPDATE stock SET n = n - 1 WHERE id = ?      with 7
  Execute INSERT INTO orders (id, item) VALUES (?, ?)  with 90, 7
  Commit
                                       <--    Began, Done (1 row), Done (1 row), Committed
```

- `Begin` can only be the first part, and `Commit` or `Rollback` only the last. Each can be left out.
- **It stops at the first part that fails.** The answers of the parts before it come, then an `Error`
  whose `part` says which. So a batch never commits after a failure.
- **A failure leaves the transaction open**, with what the earlier parts did, unless **ended** is set.
  The client mends it and goes on, or sends `Rollback`.
- Every text is parsed, and every part's place looked at, before the first part runs.
- The answers are sent when the batch has ended. Its results are sent whole: `window` is 0.
- **References** (section 7) are refused in a batch that ends its transaction (`Invalid`), since they
  would end with it. In one that leaves it open, every part's references are held under the batch's
  one request number, and a `Discard` of that number lets go of all of them.
- After a `Conflict`, a batch with its own `Begin` and `Commit` can be sent again as it is, under new
  numbers.

## 6. Commits

| Answer | What happened | Run again? |
| --- | --- | --- |
| `Committed` | It is stored, and everyone sees it. | |
| `Conflict` | Another commit changed what this one relied on. Nothing was committed. | **yes** |
| `UniqueViolation` | Another commit took a unique key this one wrote. Nothing was committed. | no |
| `CommitRefused`, `CommitFailed` | Nothing was committed, and the same again would end so. | no |
| `Unavailable` | Nothing was committed. | **yes** |
| `StatementFailed` | The flag was set and a statement had failed: all was rolled back. | no |
| `InDoubt` | **It may be committed, or not.** | **no**: send `Resume` |

- Every answer to a `Commit` ends the transaction.
- **The server never runs a transaction again**: only the client knows what it did between statements. A
  library can offer a loop on **retry**.
- **`Resume`**, sent with the transaction's number, asks again for the outcome of a commit in doubt,
  until there is an answer. Refused as `TooManyRequests`, it is sent again. The server remembers the commit for as long as the connection lives.
- **A connection lost during a commit** leaves the client not knowing. Write a row with an id of the
  client's own in the same transaction, and look for it after connecting again.
- **Requests sent without waiting**: a client that sends `INSERT`, `INSERT`, `Commit` at once could
  commit half, since a failed statement does not end its transaction. Set the `Commit`'s flag, or send a
  batch.

## 7. Large values

A BLOB can be larger than the memory of the client and of the server.

### Storing one

```text
Upload  r7 "shop"                      -->                no transaction open
Data    r7, 1 MiB; Data r7, 1 MiB ...  -->                stored as it comes
                                       <--  More r7       room for more
Finish  r7                             -->
                                       <--  Uploaded r7, 4294967296 bytes
Begin   t3 "shop"; Execute t3 INSERT INTO files VALUES (?, ?)  with 'a.iso' and upload r7
Commit  t3                             -->                no byte is copied
```

- **`Data` and `Finish` have the `Upload`'s request number.** That number stays the upload's for as long
  as the connection lives, or until `Discard`, which also ends an upload that is still being sent.
- **If the `Upload` is answered `Error`**, what was sent of it meanwhile is passed over, and its number is
  free.
- **Flow control.** A client may have sent `ahead` bytes (`Welcome`; 1 MiB) past the count in the last
  `More`, which begins at 0. Past it the connection is closed (`TooFarAhead`).
- **An upload is a parameter of any transaction on its database**, any number of times: a whole value of a
  `VALUES` row or of a `SET`, into a BLOB column that no index names. Anywhere else it is refused
  (`Invalid`, `BadUpload`), since the value would have to be in memory. After a `Conflict` the
  transaction runs again with the same upload, and nothing is sent twice.
- 4 uploads can run at once on a connection, and one with no data for 5 minutes is ended.
- An upload has no limit of length. But a commit that stores one makes the others to that database wait
  (about 5 s for 16 GiB on a small server), and a merge may take 30 s at the most: past some 60 GiB a
  commit that meets another one may stay `InDoubt` however often it is resumed.

### Reading one

- With `Execute`'s **references** flag, a query on one table gives a reference (tag 8) and a length in
  place of each large value (over 255 bytes, or stored by an upload) of a BLOB column that is a plain item
  of its result.
  `Read` gives any part of it, up to a frame, while the transaction is open.
- Without it, in a join, a subquery or a compound, and where the statement does more with the column (a
  function, a sort key, a `WHERE`, `DISTINCT`, a grouping), the value is loaded whole if it is at most
  64 MiB, and the statement is `ResultTooLong` if not.
- A reference reads the row as it was when the query ran. Once the transaction has changed the row, it
  is refused (`NoSuch`).

## 8. Error codes

| Code | Name | |
| --- | --- | --- |
| **1xx** | | **The connection** |
| 100 | `Malformed` | A frame that is not one. The connection is closed, as it is for the next three. |
| 101 | `Version` | Another version than the server's. |
| 102 | `Unexpected` | A message out of its place, such as one before login. |
| 103 | `Number` | A request's number that is 0 or still waiting, or a transaction's that does not rise. |
| 104 | `NoTransaction` | No transaction of this number is open. |
| 105 | `NoSuch` | No result, upload, reference or commit in doubt of this number. |
| **2xx** | | **Access** |
| 200 | `LoginFailed` | |
| 201 | `NotAllowed` | Not the profile's to do, or the profile is disabled or gone. |
| 202 | `NoDatabase` | |
| 203 | `DatabaseExists` | The name is taken by something that is no database. |
| 204 | `NoProfile` | |
| 205 | `BadName` | A name or a password that cannot be one. |
| **3xx** | | **The statement** |
| 300 | `Parse` | It does not parse. |
| 301 | `Unsupported` | It parses, and is not run. |
| 302 | `Invalid` | It contradicts itself, or asks for what is refused; a batch's part out of its place. |
| 303 | `Type` | An expression of the wrong type; `found` has the types. |
| 304 | `Evaluation` | A value that cannot be computed, such as a division by zero. |
| 310 to 319 | `NoTable`, `TableExists`, `NoIndex`, `IndexExists`, `NoColumn`, `DuplicateColumn`, `NoCollation`, `NoSchema`, `NoFunction`, `Ambiguous` | A name that cannot be used. |
| 320 | `NoValue` | A parameter with no value. |
| 321 | `UnusedValue` | A value no parameter uses. |
| 330 | `NotNull` | A NULL in a column that takes none. |
| 331 | `Duplicate` | A unique key another row holds. |
| 332 | `DuplicateRows` | A unique key two rows of the statement would hold. |
| 333 | `RowTooLong` | |
| 334 | `BuildWithRows` | Rows written of a table the transaction built an index on. |
| 335 | `LastVersion` | A row at its last version. |
| 336 | `LeaseInDoubt` | Row ids could not be had. The transaction goes on, and the statement can be sent again. |
| 337 | `BadDefinition` | A table or an index that cannot be defined so. |
| 338 | `BadUpload` | An upload where one cannot be stored. |
| 339 | `ValueTooLong` | A value too long for an index: over 64 MiB. |
| **4xx** | | **The commit** (section 6) |
| 400 to 405 | `Conflict`, `UniqueViolation`, `CommitRefused`, `InDoubt`, `CommitFailed`, `StatementFailed` | |
| **5xx** | | **Limits** |
| 500 | `Cancelled` | By `Cancel`. |
| 501 | `TimedOut` | By `timeout_ms`. |
| 502 | `TooMuchMemory` | The statement's rows took more than the server allows one. |
| 503 | `ResultTooLong` | |
| 504 | `Closing` | The server is stopping. |
| 505 | `TooManyTransactions` | On the connection, or on the server. |
| 506 | `TooManyRequests` | More waiting than may be. |
| 507 | `TooManyConnections` | |
| 508 | `Idle` | Nothing was asked for, for too long. |
| 509 | `TooManyUploads` | |
| 510 | `UploadTooLong` | |
| 511 | `TooFarAhead` | An upload's bytes sent past what `More` allows. The connection is closed. |
| **6xx** | | **The server** |
| 600 | `Unavailable` | The system did not answer. |
| 601 | `Internal` | |

**A query that is stopped** (500 to 503) leaves its transaction as it was. **A write that is stopped or
fails part way ends its transaction**: **ended** is set, and requests that still waited for it are each
answered `NoTransaction`.
