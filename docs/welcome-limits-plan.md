# `Welcome` gives the limits it leaves out: implementation plan

The server tells a client its limits in `Welcome`, the first thing it sends. Five that a client has to keep to are
missing, so the JavaScript library holds one as a constant, borrows another number for the second, and guesses at the
rest. This plan adds the five and has the library use them.

```text
  Welcome today                         added by this plan
  -------------                         ------------------
  version, frame,                       uploads at once on the connection             4
  transactions on the connection,       transactions open on the whole server        64
  requests waiting,                     bytes of requests waiting                64 MiB
  results held,                         idle time of a transaction                5 min
  upload bytes ahead, longest upload    idle time of a connection                10 min
```

**Status:** written on 22 December 2026 against `cf1d74d` and built the same day, all three steps
([Implementation notes](#implementation-notes)). You confirmed all eight [assumptions](#assumptions) as written. There
was no gate, so nothing is open. What it leaves (section 8) is entered in `docs/remaining_work.md`, section 5, "The SQL
server", where it took up the entry "`Welcome` saying more".

In short:

1. **Five numbers at the end of `Welcome`**, changed in place, the version still 1 (section 2).
2. **The server sends what it enforces.** Four are fields of `Limits` already. The bytes of requests waiting are a
   constant in `worker.rs` today and become a field (section 3).
3. **The JavaScript library uses four and shows all five** on `conn.limits` (section 4). Its constant for uploads goes.
4. **With the default limits nothing behaves differently.** It matters on a server whose limits were changed, where the
   library is refused or cut off today for keeping to the wrong number.

Four things are easy to miss:

- **An old client cannot read the new `Welcome`, nor a new client the old one.** A message must be consumed to its last byte, so
  the server, its command line, the vectors and the JavaScript library change together.
- **The protocol document never gives the 10 minutes** after which a silent connection is closed. A client written from
  it alone would be cut off without knowing why. This plan writes it in.
- **The server's 64 transactions are shared.** The number is how many there are, not how many are free, so a client that
  keeps to it can still be refused.
- **An upload counts twice**: among the connection's uploads, and among the server's transactions. It is not among the
  connection's 32.

## 1. What a client does without them today

| Limit | Where the library has it from | On a server with a lower one |
| --- | --- | --- |
| Uploads at once, 4 | A constant, `UPLOADS_AT_ONCE` | An upload is refused, `TooManyUploads`, and tried again up to 10 times |
| Transactions on the server, 64 | Nowhere; the pool's own cap is 32 | `pool.transaction` is refused and run again up to 10 times, then fails, where a full pool would have waited 30 s |
| Bytes of requests waiting, 64 MiB | `Welcome`'s `frame`, which is the same number | No server has a lower one: it is a constant there too. This plan makes it a setting |
| Idle transaction, 5 minutes | Nowhere | The transaction ends, and the caller could not have known when |
| Idle connection, 10 minutes | The pool pings after 4 minutes, a default chosen to fit | Every kept connection is closed between pings, and opened again |

Such a server exists only where a program embeds `magoidb_server` with its own `Limits`: `magoidb-server` has no options
for them.

## 2. The message

| Field | Type | `Limits` | |
| --- | --- | --- | --- |
| `version` to `upload` | as today | | |
| `uploads` | `u32` | `uploads` | Uploads that run at once on this connection |
| `server_transactions` | `u32` | `transactions` | Transactions open at once on the whole server, every client's, running uploads among them |
| `request_bytes` | `u64` | `request_bytes` (new) | Bytes of request bodies waiting for one transaction, at which the next is refused |
| `idle_transaction` | `u32`, ms | `idle_transaction` | How long a transaction stays open with no request, and an upload with no `Data` |
| `idle_connection` | `u32`, ms | `idle_connection` | How long a connection stays open with no frame from the client and nothing running |

- **24 bytes more**: the body grows from 34 to 58.
- **Milliseconds as `timeout_ms` has them.** A time is rounded down and one past 2^32 - 1 ms (49.7 days) is sent as that,
  so a client is never told more than it has. All ones reads as "no limit that matters", as `upload` has it.
- **The version stays 1.** Nothing is deployed, and a message is changed in place (your rule of 19 November 2026).
- **It is still sent before login**, so anyone who can connect sees the five. They are the server's settings, not its
  load: nothing in them says how busy it is or who uses it.

**What stays out**, and in the protocol document alone: numbers of the protocol rather than of a server, which cannot be
configured (1,000 parts in a batch, 2^20 values and the 4 KiB before login); the 10 s to log in, too late to be told;
and what a client can only learn by being refused (a statement's memory, connections, administrators' requests at
once).

## 3. The server

- `protocol.rs`: the five fields of `Welcome`, each with its line. `codec.rs`: written and read after `upload`.
- `lib.rs`: `Limits::request_bytes: usize`, `MAX_FRAME` by default, 1 or more. `worker.rs`: `Queue::push` takes it in
  place of the constant. The rule stays as it is: a request is refused once the bytes waiting have reached the limit, so
  one alone may be longer.
- `session.rs`, `welcome()`: the five from `Limits`, by its `short` for counts and one like it for times.
- `client.rs`: the `Welcome` it starts with gets the five. The client itself uses none: it sends one upload at a time.
- `server/vectors/server.txt`: `Welcome`'s line and bytes, by `VECTORS_BLESS=1 cargo test protocol`; no other line may
  change.

## 4. The JavaScript library

`conn.limits` is public. The names, times in ms as everywhere in the library:

```ts
interface Limits {
  // version, frame, transactions, requests, results, ahead, upload: as today
  uploads: number;            // from the server now
  serverTransactions: number;
  requestBytes: number;
  idleTransaction: number;    // Infinity for all ones
  idleConnection: number;     // Infinity for all ones
}
```

- **Uploads**: `_uploadSlot` reads `limits.uploads` already. `UPLOADS_AT_ONCE` goes, and `Limits` is `Welcome` again.
- **Bytes waiting**: the queue that holds requests back compares with `limits.requestBytes` in place of `limits.frame`.
  A request longer than the limit still goes when nothing else waits.
- **Pings**: the pool pings a connection silent for `pingAfter` or for 0.4 of its `idleConnection`, whichever is less.
  By default both are 4 minutes. An option above that is lowered too, since keeping to it would lose the connection.
  The pool looks once a second, as now, so a server that closes connections after less than some 2 seconds is not kept
  up with.
- **The pool's cap** is the lower of its `transactions` and the server's, as the last connection opened gave it. Past it
  a caller waits for a place, up to `waitFor`, where today it is refused and runs out of attempts. A refusal because
  other clients hold the places is handled as now.
- **`idleTransaction`** is shown and used by nothing: what to do with a transaction left open is the application's to
  say.
- **Before `Welcome` has come** the connection keeps the defaults it has now, with the five added. Only `Hello` goes out
  under them.

A connection used without a pool still pings only when it is asked to.

## 5. Tests

**The server**, on real sockets:

- `Welcome` carries each limit: a server started with seven limits unlike the defaults and unlike each other, each read
  back in its own field; and the defaults, by the vector.
- Times: 1.9 ms is sent as 1, `Duration::MAX` as all ones.
- `request_bytes` holds: with 1,000 bytes, behind a statement that does not end, requests are taken until 1,000 bytes
  wait, the next is refused with `TooManyRequests`, one of no bytes too, and a longer one alone is taken.

**The library, against the scripted server**:

- The limits given are the limits kept (the test there is, with the five).
- `uploads: 1`: the second upload sends nothing until the first has ended.
- `requestBytes: 200` under a frame of 64 MiB: the third request is held. The test there is, which lowers `frame`, moves
  to this field, and one stays for a frame past the longest.
- `idleConnection: 3000`: a pool pings within 2.2 s (1.2 s and a look), with `pingAfter` left alone and with it set to
  60 s.
- `serverTransactions: 2` under a pool of 32: the third `begin` sends nothing, and goes once a place is free.

**The vectors' test** gets the new line; the scripted server's `Welcome` and its codec get the fields.

**Against `magoidb-server`**: `conn.limits` equals the documented defaults, so that the README's table and the server
cannot drift apart unseen.

**Deliberate breaks**, each seen to fail a named test: two of the new fields swapped on the wire; the server's cap sent as
the connection's; the constant left in `Queue::push`; the pool's ping on `pingAfter` alone; the pool's cap on its own
option alone.

## 6. Build order

No step makes a commit. Files a script rewrites are converted back to CRLF.

1. **The server and the message** (sections 2 and 3), its tests and vectors, and the protocol document. In `server/`:
   `cargo test`, `cargo clippy --all-targets -- -D warnings`, `cargo fmt --check`. After it the JavaScript vectors' test
   fails until step 2, as it is meant to.
2. **The JavaScript library** (section 4) and its tests. `cargo build --release` in `server/` first, since its tests run
   that program; then `npm test`, whole.
3. **The deliberate breaks and the other documents** (section 7).

Nothing here needs the laptop server: no path that is measured changes.

## 7. Documentation

- `docs/client-implementors/sql-protocol.md`: the message's row and its fields (section 5 there); the limits given in
  words elsewhere pointed at their fields, the default kept beside each (waiting bytes, uploads at once, the 5 minutes
  of a transaction and of an upload); and, new, that a connection with no frame for 10 minutes and nothing running is
  closed with `Goodbye` (`Idle`), and that a `Ping` keeps it. `TooManyTransactions` says which two fields it is about.
- `docs/operators/sql-server.md`, section 5: a row for the bytes of requests waiting, 64 MiB.
- `clients/js/README.md`: the "Limits" table says which field of `conn.limits` gives each; `transactions` and `pingAfter`
  say they are lowered to the server's limits.
- `.claude/rules/js-client.md` (4 uploads and 64 MiB as fixed numbers) and `.claude/rules/server.md`: a new limit that a
  client keeps to goes in `Welcome`.
- `AGENTS.md`, and the entry in `docs/remaining_work.md` closed.

## 8. Later

- **Options of `magoidb-server` for its limits.** Without them only an embedding program can change one. Once there are
  any, this plan is what makes changing them safe for clients.
- **A connection that pings itself** without a pool.

## 9. What I checked

- **Read**: `protocol.rs`, `codec.rs`, `lib.rs`, `session.rs`, `uploads.rs` and `Queue` in `worker.rs`; `client.rs`; the
  protocol document; in the library `connection.ts`, `pool.ts`, `messages.ts`, and the tests, scripted server and codec
  that name `Welcome`.
- **Every message is consumed to its end** on both sides (`In::end`, `BodyReader.end`), so a longer `Welcome` is
  refused by a client not changed.
- **An upload and a transaction take the same permit** (`Permit::transaction`), and an upload waits for its `Data` by
  `idle_transaction`.
- **The connection's 10 minutes** run from the client's last frame, and only while no request waits for its answer
  (`Session::look`). The protocol document mentions such a limit only at the code `Idle`, with no number.
- **Not run**: anything. Section 1's third column is read from the code, not seen.

## Assumptions

**Confirmed by you as written**, all eight, on 22 December 2026. Each with its other choice:

1. **These five fields.** *Other choice:* also what a client can only meet by being refused, such as the memory a
   statement may take.
2. **At the end of `Welcome`, the version still 1.** *Other choice:* version 2, so that an old client is told `Version`
   in place of finding a malformed frame.
3. **Fixed fields.** *Other choice:* a list of names and numbers, which a client could read past what it does not know,
   so that the next limit breaks nobody; more to write and to check in every language.
4. **`request_bytes` becomes a field of `Limits`.** *Other choice:* the constant stays and is only said, which gives
   clients a number they have as `frame`.
5. **Before login, as `Welcome` is.** *Other choice:* the five in the answer to `Login`, which is a plain `Ok` today.
6. **The pool lowers its cap to the server's.** *Other choice:* shown alone, and the pool's option kept as given.
7. **A `pingAfter` above what the server allows is lowered.** *Other choice:* an option given is kept, and only the
   default follows the server.
8. **The library shows `idleTransaction` and does nothing with it.** *Other choice:* a warning, or a ping of its own for a
   transaction left open, which would defeat the limit.

## Implementation notes

**Step 1: the server and the message** (22 December 2026), as sections 2 and 3 have it. `Welcome`'s line and bytes are the
only ones of the vectors that changed. The protocol document also says, new, that a request that takes the waiting bytes
past the limit is accepted, and that a silent connection is closed even with transactions open.

- **A server with a `request_bytes` of 0 does not start** (`Server::start`, `InvalidInput`), added after the build at your
  word: with 0 every request behind a `Begin` would be refused. The other limits are not checked.
- **Tests**: `server/src/tests/welcome.rs`, new (4), and `a_transactions_queue_has_an_end_in_bytes` beside the test of the
  queue's count. The first gives all ten configurable limits a value of their own, where section 5 says seven. Its
  servers are never logged in to: with an idle limit of 1.9 ms the usual setup, which runs a transaction, would be cut off.

**Step 2: the JavaScript library** (22 December 2026), as section 4 has it. `Limits` is a name for `Welcome`.

- **The server's cap is taken as 1 at the least** in the pool, since even `withConnection` needs a place to find a
  connection by.
- **Tests**, 7 more: the all-ones limits, a request longer than `requestBytes`, `uploads: 1`, the pool's ping (two) and its
  cap, and the real server's defaults. The ping's allows up to 2.8 s, where section 5 says 2.2, for a slow machine's timers:
  the server would close at 3 s. The test of `frame` as the queue's limit moved to `requestBytes`; the one of a frame past
  the longest stays.

**Step 3: the breaks and the documents** (22 December 2026). The server's breaks were made in the tree and undone, the
library's in copies of its build. Section 5's five, and four more:

| Break | Named tests that failed |
| --- | --- |
| Two of the fields (`uploads`, `server_transactions`) swapped, written and read alike | `every_message_goes_there_and_back_as_its_vector_says`, alone |
| The two times swapped as written | The same, and all three of `welcome.rs` |
| The server's cap sent as the connection's | `welcome_gives_each_limit_in_its_own_field`, `the_defaults_are_those_documented` |
| The constant left in `Queue::push` | `a_transactions_queue_has_an_end_in_bytes` |
| The pool's ping on `pingAfter` alone | the pool pings within the server's idleConnection, both |
| The pool's cap on its own option alone | the pool opens no more transactions than the server allows in all |
| `frame` left as the limit of the bytes waiting | requests waiting whose bytes reach Welcome's requestBytes hold back the next, one of no bytes too; a request longer than Welcome's requestBytes goes once nothing else waits |
| Uploads at once a constant | past Welcome's uploads at once, the next sends nothing until one has ended |
| All ones read as a time | Welcome's times and lengths of all ones are no limit |

The pool's cap first failed only by its test never ending; the test now says so at once.
