# Block services: implementation plan

This is a plan for the two services that store the database's data across several
servers, and for the client that writes to them. In the first implementation every
service runs in its own thread inside one process and they talk only by messages. Real
networking comes later and is not designed here.

Decisions that came from you are marked **(decided)**. Points you accepted when I
proposed them are marked **(agreed)**. Everything else is my choice, and the ones worth
your attention are listed in [Assumptions to confirm](#assumptions-to-confirm), each now
with your answer.

**Status:** build steps 1 to 7 and 9 are implemented. Step 8 is skipped (assumption
5). Where the code departs from the plan, [Implementation notes](#implementation-notes)
says so.

Three things differ from your original description. They follow from separating the
alloc_id from the position in the block:

- `write_to` takes an alloc_id chosen by the client. It no longer returns one.
- An alloc_id holds no pointer into the block. Each server keeps an index from id to
  position.
- Several clients can write to the same block at once, with no coordination between the
  block servers.

One thing differs from what I told you in discussion: a seal keeps the **union** of the
allocations the servers hold, not the intersection. Section 8 says why.

## 1. Terms

"Block" already has a meaning in this code base, so this plan fixes the words:

| Term | Meaning |
| --- | --- |
| **Block** | A file of about 32 MiB held by block servers, identified by a `block_id`. This is your glossary's meaning. **(decided)** |
| **Allocation** | One run of bytes stored in a block by one `write_to`, identified by an `alloc_id`. |
| **Server set** | The block servers that hold one block: two or three of them. **(decided)** |
| **Open block** | A block that still accepts allocations (your "mutable state"). |
| **Sealed block** | A block that has been rewritten into its final, read-only form (your "immutable state"). |
| **Client** | The code that stores and fetches allocations. The B-tree uses it. |

The existing `BlockStore` trait stores what this plan calls allocations. Its `BlockKey`
is an `alloc_id`, and one B-tree node (a leaf or a branch) is one allocation. The trait's
name stays as it is.

## 2. Overview

```
        B-tree
          |
   ClusterBlockStore            (the client: implements BlockStore)
     |            |
     |  messages  |
     v            v
 lookup       block server 1, 2, 3 ...
 service      (each: a directory of block files)
```

- **Block storage service** **(decided)**: one or more block servers. Each stores blocks
  as files under a path in its local file system.
- **Block lookup service** **(decided)**: maps a `block_id` to its server set, and hands
  out new `block_id`s in sequence.
- **Client**: caches the block it is writing to. It writes each allocation to every
  server in the set, and moves to another block when a write fails. **(decided)**

How a write works, in short:

1. The client picks the alloc_id itself.
2. It sends the bytes to every server in the block's set.
3. The write counts only when every server has acknowledged it.
4. If any server refuses or does not answer, the client writes the same bytes to a
   different block under a new alloc_id. Copies left behind on some servers are *orphans*:
   nobody holds their id, so nobody reads them.

Because each server only has to store an id and its bytes, the servers never have to
agree on an order or a position. That removes the race you asked about.

## 3. Messaging

This section is the part that has to survive the move to a network.

### Rules

These hold from the first implementation, so that going cross-network later means
replacing the transport and nothing else:

1. **Services share no memory.** A service owns its state. Nothing is passed between
   services except messages.
2. **Messages are bytes.** Each message is encoded to a frame before it is sent and
   decoded on arrival, even inside one process. A message therefore cannot carry a
   reference, a channel or a lock.
3. **A reply is an ordinary message.** It goes to the sender's address and repeats the
   request's id. No message contains a reply channel.
4. **Any message can be lost, delayed, duplicated or reordered.** So every handler gives
   the same result when it sees a request twice, and every caller uses a timeout.
5. **A handler never waits for another service.** It reads one message, changes its own
   state, and sends zero or more messages. Work that spans several messages, such as a
   seal, is kept as state inside the service.
6. **Time is passed in.** A handler is given the current time and never reads a clock.
7. **Large transfers go in pieces.** No frame is larger than `max_frame` (2 MiB).

Rules 5 and 6 let the same service code run on threads and in a single-threaded test
with a seeded schedule.

### Frames

Integers are little-endian, as in the B-tree.

```
frame:  [version: u8] [kind: u8] [reserved: u16 = 0] [request id: u64]
        [from: u64] [body length: u32] [body]
```

`kind` says which message the body is. A reply carries the request id of the message it
answers. Each message type has a hand-written `encode` and `decode`, since the package
has no dependencies. `decode` rejects a frame that is short, too long or of an unknown
kind.

### Addresses and the transport

A `NodeId` is a 64-bit address for one service or one client. The lookup service has a
well-known `NodeId`.

```rust
pub struct NodeId(u64);
pub struct Time(u64);                      // milliseconds since the network started

pub trait Endpoint {
    fn id(&self) -> NodeId;
    fn now(&self) -> Time;
    fn send(&self, to: NodeId, frame: Vec<u8>);   // never blocks, never reports delivery
    fn recv(&self, timeout: Duration) -> Option<(NodeId, Vec<u8>)>;
}
```

`send` reports nothing on purpose. A caller learns that a message arrived only from a
reply, as it will over a network.

Two implementations:

- **`LocalNetwork`**: the real one for now. Each endpoint has a `std::sync::mpsc`
  channel as its inbox, and the network holds the table from `NodeId` to sender.
- **`SimNetwork`**: for tests. It runs every service on the calling thread, holds the
  frames in flight in a queue, and uses a seeded generator to choose what is delivered
  next, what is dropped and what is duplicated. It owns the clock. A client's `recv`
  steps the simulation until a frame for that client arrives or the timeout passes.

### Services

```rust
pub trait Service {
    fn handle(&mut self, from: NodeId, message: Message, now: Time, out: &mut Outbox);
    fn tick(&mut self, now: Time, out: &mut Outbox);
}
```

`Outbox` collects the messages a handler wants sent. A runner owns the loop: it waits on
the endpoint, decodes the frame, calls `handle`, then encodes and sends the outbox. When
nothing arrives for `tick_interval` it calls `tick`, which is where timeouts are noticed.
On `LocalNetwork` each service gets one thread running this loop. The loop ends when its
endpoint is closed.

The client is not a `Service`. It runs on the caller's thread, sends requests and blocks
on `recv` until the replies arrive or its timeout passes. It ignores a reply whose
request id it is no longer waiting for.

### Deferred to the networking work

Named here so they are not forgotten, and not decided:

- sockets, connection handling and how frames are delimited on a stream
- how a node finds the lookup service and the other servers
- authentication and encryption between nodes
- whether a server's identity and its address are different things (here they are the
  same `NodeId`)
- back-pressure when a node sends faster than another can read

## 4. Ids

| Id | Width | Issued by | Notes |
| --- | --- | --- | --- |
| `block_id` | 64 bits | lookup service | A counter. In sequence, never reused. **(decided)** |
| `client_id` | 32 bits | lookup service | A new one each time a client starts. Never reused, so a restarted client cannot repeat an id it used before. |
| `seq` | 32 bits | the client | Counts the client's allocations in one block, from 0. |

An alloc_id is the three together and fills a `BlockKey` exactly:

```
alloc_id (u128):  [block_id: 64 bits] [client_id: 32 bits] [seq: 32 bits]
                   most significant                  least significant
```

Numeric order of alloc_ids is therefore order by block, then client, then the order that
client wrote in. That is the sort order for sealed blocks. **(agreed)**

`BlockKey` stays opaque to the B-tree. Only the client and the servers take it apart.

## 5. Block storage service

A block server owns one directory. Each block is one file in it, named by its `block_id`
and its state.

### Messages it handles

| Message | Reply | Behaviour |
| --- | --- | --- |
| `NewBlock(block_id)` | `Ok` | Creates an empty open block. If the block already exists, it does nothing and still replies `Ok`. **(decided, made repeatable)** |
| `WriteTo(alloc_id, checksum, bytes)` | `Written { full }` or `Rejected(reason)` | Stores the allocation. See the rules below. **(decided, with the id now chosen by the client)** |
| `Read(alloc_id, neighbours)` | `Allocation`, `Chunk` or `NotFound` | See [Reading](#reading). |
| `Freeze`, `Build`, `Fetch`, `Drop` | | Sealing and repair, sections 8 and 9. |
| `FetchAllocations`, `ReadSealed` | pieces | Sent by another block server during a seal or a repair. |

### Open block file

```
header:  [magic: 4 bytes] [version: u16] [reserved: u16] [block_id: u64]
entry:   [client_id: u32] [seq: u32] [length: u32] [checksum: u32] [bytes]
```

Entries are appended in the order they arrive, so two servers hold the same block with
different layouts. The checksum is CRC-32C over the entry's id, length and bytes. The
server keeps an index in memory for each open block, from `(client_id, seq)` to the
entry's position.

### Write rules

A server handles one message at a time, so each `WriteTo` is atomic on that server.
**(decided)**

The rules are checked in this order:

1. If the bytes do not match the checksum, or are longer than `max_allocation`:
   `Rejected`.
2. If the block is open or frozen and the server already holds this alloc_id with the
   same length and checksum: reply `Written` and store nothing. This makes a retry safe.
   It is also safe on a frozen block, because the allocation was stored before the
   freeze and so is in the list the server reported.
3. If it holds this alloc_id with a different length or checksum: `Rejected`. This can
   only come from a faulty client.
4. If the block does not exist, is frozen or is sealed: `Rejected`.
5. If the entry would take the file past `hard_limit`: `Rejected(Full)`.
6. Otherwise append the entry, and reply `Written`. `full` is set when the file has
   reached `soft_limit`.

The reply is sent only after the entry is in the file. With `sync_writes` on, it is sent
only after the file has been synced to disk.

### Two limits **(agreed)**

| Setting | Default | Meaning |
| --- | --- | --- |
| `soft_limit` | 32 MiB | Past this, writes are still accepted but answered with `full`, which tells the client to move on. |
| `hard_limit` | 36 MiB | Past this, writes are refused. |
| `max_allocation` | 1 MiB | The largest single allocation. |

The gap between the limits is the leeway you suggested. Each client sharing the block
can land writes after the block passes `soft_limit`, until it sees its first `full`
reply. So the overrun is bounded by the number of clients sharing the block times what
each has in flight, and a server refuses a write only when that exceeds the gap. When it
does happen, the client's move-on rule handles it. The config is rejected unless the gap
is at least `max_allocation`.

### Reading

- **Open block**: the server replies with that one allocation.
- **Sealed block**: the server replies with the whole chunk that holds the allocation,
  as it is stored (section 8). The chunk describes itself, so the client gets every
  allocation in it. With `neighbours` off, the server replies with the one allocation.
  **(agreed)**

### Recovery

When a server starts, it scans each open block file and rebuilds the index. It stops at
the first entry that is incomplete or fails its checksum, and truncates the file there.
A sealed file is checked against the checksum in its footer. (Since changed: startup
checks only a sealed file's metadata, and a scrub on the disk worker reads it whole
later. See `docs/load-findings-plan.md`, section 4.)

A server can therefore come back without an allocation it had acknowledged, if
`sync_writes` was off. The seal's union rule repairs that from the other servers.

## 6. Block lookup service

One instance. It is the only place that knows which servers hold which block.

### State

- the next `block_id` and the next `client_id`
- for each block: its server set, its state (`Open`, `Sealing` or `Sealed` with length
  and checksum), and which servers hold the sealed copy
- for each block server: when it was last heard from
- the *open pool*: the open blocks it is currently handing out

### Messages it handles

| Message | From | Reply |
| --- | --- | --- |
| `RegisterClient` | client | `ClientRegistered(client_id)` |
| `NextBlock(full: Option<block_id>, failed: Option<block_id>)` | client | `BlockAssigned(block_id, servers)` or `NoServers` |
| `Locate(block_id)` | client | `Located(servers, state)` or `NotFound` |
| `RegisterServer(blocks held, with state and checksum)` | block server | instructions: `Fetch` or `Drop` for each block that is out of date |
| `Heartbeat` | block server | none |
| `RequestSeal(block_id)` | block server | none |

### Sharing open blocks

This is what stops the number of block files growing with the number of clients.

- The pool holds `open_pool_size` open blocks (default 2). `NextBlock` hands them out in
  turn, so many clients get the same block.
- A block leaves the pool when a client reports it as `full` or a server asks for it
  to be sealed. The lookup service then starts sealing it and adds a new block to the
  pool. **(decided: only `full` seals)** A block reported as `failed` stays in the pool:
  the lookup service just hands that client another block if the pool has one.
- A new block gets the next `block_id` and a server set of `replication` servers
  (default 3), chosen in rotation from the servers that are alive. If fewer than
  `replication` are alive, `NextBlock` replies `NoServers`.
- The client that receives a block sends `NewBlock` to its servers before writing.
  Several clients may do this for the same block, which is why `NewBlock` is repeatable.
  **(decided: the client creates the block)**

An open block's server set never changes. If one of its servers is lost, the block is
sealed, and the sealed copy is then repaired (section 9).

### Durable state

The lookup service appends every change to a journal file and replays it when it starts:
ids issued, blocks created, seals started, seals finished and changes to who holds a
sealed copy. Ids are reserved in batches so that issuing one does not always cost a
write.

There is one lookup service and no standby. Making it highly available is a later
decision.

## 7. The client

`ClusterBlockStore` is a new `BlockStore` backend in `src/block_store/cluster.rs`. The
B-tree runs on it unchanged.

### Writing

```
write(bytes):
  repeat up to max_attempts times:
    if there is no current block:
        ask the lookup service: NextBlock(the block found full, the block that just failed)
        send NewBlock to every server in the set and wait for every Ok
    alloc_id = (current block, client_id, next seq)
    send WriteTo(alloc_id, checksum, bytes) to every server in the set
    wait for every reply, up to request_timeout
    if every server replied Written:
        if any reply had full set: forget the current block and report it as full
        return alloc_id
    otherwise:
        forget the current block
        if a server refused with Full: report it as full, else as failed
  fail with Unavailable
```

- The alloc_id is returned to the B-tree only after every server has acknowledged it. So
  an id that anyone holds can be read from any server in the set.
- A write that failed on some servers leaves orphans. They are never read. They cost
  space, in the open block and in the sealed one, until space is reclaimed (section 15).
- A failed write does not seal the block. **(decided)** The client reports the block
  as `failed` and gets another one. A block that has lost a server is sealed when the
  lookup service sees the server as lost (section 9).

### Reading

```
read(alloc_id):
  if the cache holds it: return it
  find the server set for its block: from the client's own table, else Locate
  for each server in the set, starting at a different one each time:
      send Read(alloc_id, neighbours) and wait up to request_timeout
      on Allocation or Chunk: check the checksum, cache what arrived, return the bytes
  if no server had it: Locate again and retry once, then fail
```

Every server in the set says `NotFound`: the result is `NotFound`. No server answers: the
result is `Unavailable`.

### Cache and the neighbour count

The client keeps allocations in a cache of `cache_budget` bytes (default 16 MiB),
dropping the oldest first. Allocations never change, so nothing in the cache ever goes
stale.

Allocations that arrived as neighbours are marked. The client counts how many neighbours
it received and how many it later used. Those two numbers say whether returning the whole
chunk is paying off, and whether the server-side walk (section 15) is worth building.

### Fit with `BlockStore`

- `read` takes `&self` but has to send messages and fill the cache. The client keeps
  that state behind `RefCell`. It is used from one thread, like the B-tree.
- `free` returns an error, `Unsupported`. The B-tree never calls it. Reclaiming space is
  section 15.
- `BlockStoreError` gains variants: `Unavailable` (no reply in time, or too few
  servers), `Corrupt` (a checksum did not match), `TooLarge` (over `max_allocation`) and
  `Unsupported`.

## 8. Sealing

Sealing turns an open block into its final form: one file, the same on every server in
the set, compressed, and laid out for fast reads of single allocations. **(agreed)**

### What starts a seal

| Trigger | Noticed by |
| --- | --- |
| The block is full: a `Written` reply had `full` set | a client, which reports it in `NextBlock` |
| A write was refused with `Full` | a client, in the same way. A write refused for another reason, or timed out, does not seal. **(decided)** |
| The block has been open longer than `max_open_age` **(decided: after some time)** | a block server, in `tick`, which sends `RequestSeal` |
| A server in the block's set stopped sending heartbeats | the lookup service |

The lookup service is not on the write path, so it cannot know a block's age or fill
itself. It coordinates every seal.

### Steps

1. **Start.** The lookup service marks the block `Sealing`, journals that, and takes it
   out of the pool.
2. **Freeze.** It sends `Freeze` to every server in the set. A server stops accepting
   new allocations for the block and replies with the ids it holds. The ids are sent as
   runs, `(client_id, first seq, count)`, and in pieces if they are many.
   A server that never created the block replies with an empty list.
3. **Decide the contents.** Once every server has replied, or `seal_timeout` has passed
   with at least one reply, the final contents are the **union** of the replies. With no
   reply at all, the block stays `Sealing` and step 2 is sent again.
4. **Build.** The server that holds the most becomes the builder. (Since then, a tie
   goes to the server with the fewest builds under way, then round the set by block
   id: `docs/load-findings-plan.md`, section 1.) The lookup service
   sends it `Build` with the final list and the servers that replied. The builder asks
   those servers for the allocations it lacks (`FetchAllocations`), then writes the
   sealed file under a temporary name, syncs it, and renames it into place. It replies
   `Built(length, checksum)`.
5. **Record.** The lookup service journals `Sealed(length, checksum)`. From this point
   that checksum identifies the block.
6. **Copy.** The lookup service sends `Fetch(block_id, from, length, checksum)` to the
   other servers. Each one pulls the file from the builder in pieces (`ReadSealed`),
   checks the checksum, renames it into place, deletes its open file and replies. The
   lookup service records each server that now holds the sealed copy.

A server keeps answering reads from its open file until its sealed file is in place.

### Why the union

In discussion I said intersection. I have changed it, for this reason: a server can lose
an allocation it acknowledged, through a torn write at a crash or a write that was not
yet synced. Its list would then leave out an allocation that clients hold the id for,
and an intersection would delete it from every server.

With the union, an allocation survives if any one server that replied still has it.
The price is that orphans are kept in the sealed block. That space is bounded by the
writes that failed while the block was open.

### If the lookup service restarts during a seal

The journal says the block is `Sealing`, so it starts again from step 2. Both steps are
safe to repeat:

- A server that is already frozen sends its list again.
- A server that already holds a sealed file replies `AlreadySealed(length, checksum)`.
  The lookup service adopts that file as the result and goes to step 5.

If two sealed versions of a block ever exist, the one in the journal wins, and a server
holding another is told to fetch the journaled one. Both versions hold every allocation
that survived on the servers they were built from. They can differ only in orphans.

### Sealed block file

```
file:         [header] [chunk] [chunk] ... [dictionary] [chunk table] [footer]
header:       [magic: 4 bytes] [version: u16] [codec: u8] [reserved: u8] [block_id: u64]
chunk table:  one row per chunk:
              [first client_id: u32] [first seq: u32] [file offset: u64]
              [stored length: u32] [raw length: u32] [checksum: u32]
footer:       [chunk table offset: u64] [chunk count: u32]
              [dictionary offset: u64] [dictionary length: u32]
              [file checksum: u32] [magic: 4 bytes]
```

(Since then this is version 1. Version 2, which the builder now writes, adds a
metadata checksum before the file checksum, over the header, the dictionary, the chunk
table and the footer's first four fields. Version 1 files are no longer read. See
`src/block_server/sealed.rs` and `docs/load-findings-plan.md`, section 4.)

A chunk, before compression:

```
[count: u32]   then count x [client_id: u32] [seq: u32] [length: u32]   then the bytes, in the same order
```

- Allocations are sorted by `(client_id, seq)` and packed into chunks of about
  `chunk_size` raw bytes (default 32 KiB). An allocation larger than that gets a chunk to
  itself. **(agreed)**
- Each chunk is compressed on its own, so reading one allocation decompresses one chunk.
  **(agreed)**
- A chunk lists what it holds. That is what lets a server send a chunk as stored and the
  client unpack every allocation from it.
- To find an allocation: binary-search the chunk table for the last chunk whose first id
  is not above it, read that chunk, and look through its list.
- Only the builder creates the file and the others copy it. So the copies are identical
  byte for byte without requiring every server to compress in exactly the same way.

### Compression

The package has no dependencies, and compression needs either one or a hand-written
codec. So the first implementation has a single codec, `none`, which stores chunks as
they are. The `codec` byte and the dictionary fields are in the format from the start,
so adding a real codec changes no layout. Which codec to add is assumption 5.

## 9. Repair

Block servers send `Heartbeat` every `heartbeat_interval`. A server not heard from for
`heartbeat_timeout` is treated as lost.

- **A lost server holding an open block.** The block is sealed from the servers that
  remain (section 8), then handled as below.
- **A lost server holding a sealed block.** The lookup service picks a live server
  outside the set and sends it `Fetch`, naming a server that holds the sealed copy. When
  it replies, it replaces the lost server in the set.
- **A server that comes back.** Its `RegisterServer` lists the blocks it holds. The
  lookup service compares them with its own records and replies, for each block that
  differs: `Fetch` the journaled sealed copy, or `Drop` a block it is no longer in the
  set for.
- **A server that comes back while its block is still `Sealing`.** There is no sealed
  copy yet, so it is sent `Freeze`. If the contents have not been decided, its list
  joins the union. If they have, its reply is ignored and it is sent `Fetch` once the
  seal is recorded.

## 10. Failures

| What fails | What happens |
| --- | --- |
| A `WriteTo` or its reply is lost | The client's timeout passes. It moves to another block and writes again under a new id. The first copy is an orphan. |
| Two clients fill the last space in a block at once | Each server accepts both until `hard_limit`. If one server does refuse, that client moves on and its copies elsewhere are orphans. No id is ever given to two allocations. |
| A block server stops while a block is open | Writes to that block time out, the clients move on, and the block is sealed from the remaining servers. |
| A block server restarts with a torn last entry | It truncates the entry. If the allocation was acknowledged, the seal restores it from another server. |
| A server is down during a seal | The seal uses the servers that replied. The server is given the sealed file when it returns. |
| The builder stops during a seal | `seal_timeout` passes and the lookup service starts the seal again with another builder. |
| The lookup service stops | Clients keep writing to their current blocks and reading blocks whose server sets they already know. `NextBlock`, `Locate` and seals wait until it is back. |
| Every server in a set loses the same allocation | It is lost. Replication is the only protection, as with any replicated store. |
| A client stops mid-write | Its partial copies are orphans. |

## 11. Configuration

```rust
pub struct BlockServerConfig {
    pub soft_limit: u64,        // default 32 MiB
    pub hard_limit: u64,        // default 36 MiB
    pub max_allocation: u32,    // default 1 MiB
    pub chunk_size: u32,        // default 32 KiB
    pub max_open_age: Duration, // default 10 minutes
    pub sync_writes: bool,      // default true
    pub max_open_files: usize,  // default 256, added after the build (Implementation notes)
}

pub struct LookupConfig {
    pub replication: usize,          // default 3
    pub open_pool_size: usize,       // default 2
    pub heartbeat_timeout: Duration, // default 10 seconds
    pub seal_timeout: Duration,      // default 30 seconds
}

pub struct ClientConfig {
    pub request_timeout: Duration, // default 5 seconds
    pub max_attempts: usize,       // default 3
    pub cache_budget: usize,       // default 16 MiB
    pub neighbours: bool,          // default true
}
```

Tests use tiny values, as the B-tree tests do: for example a `soft_limit` of 1024 bytes,
a `hard_limit` of 1536, a `max_allocation` of 256 and a `chunk_size` of 128. A few dozen
B-tree nodes then fill, seal and chunk several blocks.

## 12. Files

| File | Contents |
| --- | --- |
| `src/wire.rs` | `NodeId`, `Time`, the frame layout, the primitives for encoding and decoding, CRC-32C |
| `src/wire/message.rs` | The `Message` enum with `encode` and `decode` for every message |
| `src/transport.rs` | The `Endpoint` trait |
| `src/transport/local.rs` | `LocalNetwork`: channels and threads |
| `src/transport/sim.rs` | `SimNetwork`: the seeded single-threaded network for tests |
| `src/service.rs` | The `Service` trait, `Outbox` and the runner loop |
| `src/block_server.rs` | The block storage service: message handling and config |
| `src/block_server/open.rs` | The open block file, its index and recovery |
| `src/block_server/sealed.rs` | The sealed block file: building, the chunk table, lookups, the codec |
| `src/block_server/seal.rs` | The server's side of freezing, building and fetching |
| `src/lookup.rs` | The block lookup service: message handling, the pool, placement and config |
| `src/lookup/journal.rs` | The journal file and replay |
| `src/lookup/seal.rs` | The seal coordinator and repair |
| `src/block_store/cluster.rs` | `ClusterBlockStore`, the client |
| `src/block_store.rs` | New `BlockStoreError` variants |
| `src/test_support.rs` | `#[cfg(test)]`: the seeded generator, moved from the B-tree tests |
| `src/btree/tests/support.rs`, `src/btree/tests/model.rs` | `TestStore` and the model test made generic over the wrapped store |
| `src/lib.rs` | The new modules |

## 13. Tests

**Wire.** Every message survives encode then decode. `decode` rejects truncated frames,
oversized frames and unknown kinds, checked with frames cut at every length.

**Open block file.** Append and read back. Reopen and get the same index. A file cut at
every byte offset recovers to its last whole entry. A repeated `WriteTo` stores nothing.
The same id with different bytes is rejected. The soft and hard limits behave as in
section 5.

**Sealed block file.** Build from a set of allocations and read every one back. Chunk
boundaries: an allocation larger than `chunk_size`, a block of one allocation, an empty
block. A corrupted chunk or footer is detected.

**The capacity race.** Two clients each send a last allocation to a nearly full block,
delivered to two servers in opposite orders. With leeway, both are stored on both. With
the gap shrunk for the test so that one is refused, each client ends with exactly one id
that reads back correctly from every server.

**Seal protocol**, driven message by message on `SimNetwork`:

- a seal with every server present
- a server down during the freeze, which then returns
- a server that lost an acknowledged allocation: the sealed block still has it
- a write in flight during the freeze, reaching some servers before it and some after
- the lookup service restarting after each step
- the builder stopping part-way

**Model test.** Several rounds of: write random allocations, read random earlier ones,
on a `SimNetwork` that drops, delays, duplicates and reorders frames and stops and
restarts servers. The model is a map from alloc_id to bytes. The check after every round:
each id that a write returned reads back the same bytes, from every server that is up,
before and after its block is sealed. It runs across many seeds and the tiny configs.

**Shared test support.** The seeded generator `Rng` is private to the B-tree tests
today. It moves to a new `#[cfg(test)]` module, `src/test_support.rs`, so these tests
can use it too.

**B-tree on the cluster.** The B-tree model test runs with `ClusterBlockStore`
underneath, on `SimNetwork` and with small block limits so that the tree's nodes spread
over many sealed blocks. That needs two changes to the existing test code, which is
written for one concrete store:

- `TestStore` wraps a `MemoryBlockStore` directly. It becomes generic over the store it
  wraps, with `MemoryBlockStore` as the default, so its call counts and injected
  failures work over the cluster as well.
- The model test's `run` and the helpers `assert_matches`, `assert_snapshot_matches`
  and `open` name `BTree<TestStore>`. They take the wrapped store as a parameter.

For this run `max_allocation` must be at least the largest root block the test configs
produce, which is 964 bytes (24 entries), so it uses 1024 with limits of 4096 and 6144.

**Threads.** One end-to-end test on `LocalNetwork` with real threads: a lookup service,
three block servers and several clients on their own threads writing at once, then
everything read back.

**Neighbour count.** After flushing a tree and sealing its blocks, a fresh client walks
the tree. The test checks that the neighbour counters move and reports the hit rate.

## 14. Build order

Each step ends with `cargo test`, `cargo clippy --all-targets -- -D warnings` and
`cargo fmt --check` passing.

1. **Wire.** Ids, frames, the message enum, encode and decode, CRC-32C.
2. **Transport and services.** `Endpoint`, `LocalNetwork`, `SimNetwork`, the `Service`
   trait and the runner. Tested with a service that echoes.
3. **Block server, open blocks.** The file, `NewBlock`, `WriteTo`, `Read` and recovery.
4. **Lookup service.** Registration, client ids, the open pool, placement, `Locate` and
   the journal.
5. **Client.** `ClusterBlockStore` with the write path, the read path and the cache. At
   the end of this step the B-tree runs end to end on threads. Full blocks are left
   open, since nothing seals them yet.
6. **Sealing.** The triggers, the six steps, the sealed file with the `none` codec,
   reads from sealed blocks, chunk replies and the neighbour count.
7. **Repair.** Heartbeats, lost servers, returning servers, and the lookup service
   restarting mid-seal. The model test with faults starts here.
8. **Compression.** A real codec and the dictionary, once assumption 5 is settled.
9. **Tidy-up.** Update the Architecture section of `AGENTS.md`.

## 15. Later

Not part of this plan:

- **Networking.** Section 3 lists what is deferred.
- **Where the tree's root is kept.** A flush produces a new root key, and none of these
  services stores it. Something must hold "the current root" for a tree before a second
  client can open it.
- **A highly available lookup service.**
- **Reclaiming space.** `free`, dropping blocks that no kept version of a tree uses, and
  rewriting sealed blocks to remove orphans and dead allocations.
- **The server-side walk.** A block server following branch entries itself and returning
  a whole path. Build it only if the neighbour count shows that bottom-level round trips
  still dominate.
- **Batched writes.** A B-tree flush writes its nodes one at a time, and each is a round
  trip to every server in the set. Over a real network that will want sending many
  allocations at once and waiting for them together, which the `BlockStore` trait cannot
  express today.
- **Read-ahead for open blocks.**

## Assumptions to confirm

Your answers, given before coding started:

- **1, union:** accepted.
- **3, the lookup service coordinates seals:** accepted.
- **5, compression:** stay on the `none` codec and skip step 8.
- **7, every server must acknowledge a write:** accepted. **Only `full` seals a block:**
  a failed write just gets the client another block. Sections 6, 7 and 8 now say so.
- **16, one builder, the others copy:** accepted.
- **2, 4, 6, 8 to 15:** accepted as written.

1. **Union at the seal, not intersection** (section 8). It keeps orphans in sealed
   blocks in exchange for surviving a server that lost an acknowledged write. The
   alternative is the intersection, which drops orphans, but then every write must be
   synced before it is acknowledged and a server that recovered short must be left out
   of the seal.
2. **Messages are encoded to bytes from the start** (section 3). It costs hand-written
   encoders now and guarantees nothing in-process leaks into the protocol. The
   alternative is to pass Rust values over the channels and add encoding with the
   networking work.
3. **The lookup service coordinates seals**, and block servers report a block's age to
   it. Your description put the time limit on the block server. The server still notices
   it, but it asks for the seal and does not seal on its own, because all the servers in
   a set have to seal to the same contents.
4. **Open blocks are shared through a small pool** (section 6), with `open_pool_size`
   defaulting to 2. A larger pool spreads concurrent writers over more blocks. A pool of
   one block per client would bring back the many-files problem.
5. **Compression is a later step, behind a codec byte.** The choice to make then: add a
   dependency (`zstd` gives dictionaries and the best ratio but builds C code,
   `lz4_flex` is pure Rust and faster to decompress), or hand-write a simple LZ4 codec
   and keep the package free of dependencies.
6. **alloc_id layout**: 64 bits of `block_id`, 32 of `client_id`, 32 of `seq`. That
   allows about 4 billion client starts over the life of a cluster and 4 billion
   allocations per client per block.
7. **A write needs every server in the set.** One slow or dead server makes writes to
   that block fail until clients move on, and the block is then sealed. The alternative,
   accepting a majority, needs the read path to cope with servers that lack an
   allocation.
   Related: **a failed write and a full block are reported the same way, and both seal
   the block.** A client that cannot reach one server will therefore cause a block to
   be sealed part-full on each attempt, until the lookup service sees that server as
   lost and stops placing blocks on it. The alternative is that only `full` seals, and
   a plain failure just gets the client a different block.
8. **`replication` is fixed, and too few live servers is an error.** The alternative is
   to create blocks with fewer copies and repair them later.
9. **`free` returns `Unsupported`.** The alternative is to accept the call and do
   nothing, which would break the trait's promise that a freed key reads as `NotFound`.
10. **CRC-32C everywhere**, for entries, chunks and whole sealed files. It catches
    accidental damage. It is not a defence against deliberate tampering, and a longer
    hash for whole files is an easy later change.
11. **`sync_writes` defaults to on**, so an acknowledged write is on disk. Tests turn it
    off for speed. Syncing each write is slow, and grouping several writes into one sync
    is left for later. (Taken up by `docs/service-throughput-plan.md`, step 2: appends
    are synced once at each batch's sync point, and replies that depend on them wait
    for it.)
12. **One thread per service, and file work is done in the handler.** Building a sealed
    block therefore holds up that server's other requests for the length of one file
    write. Moving that work off the thread is left until it matters. (Taken up by
    `docs/service-throughput-plan.md`: step 3 moved building, checking and scrubbing
    sealed files to a disk worker, and step 5 reads of sealed blocks to read workers.
    The service itself is still one thread; `docs/sync-thread-plan.md` plans moving its
    sync point to another.)
13. **Limits**: 32 MiB soft, 36 MiB hard, 1 MiB per allocation, 32 KiB chunks, a block
    sealed 10 minutes after it was created. All configurable.
14. **A server's address is its identity** for now: one `NodeId`, given to the service
    when it is started. Section 3 lists this among the networking decisions.
15. **Names**: modules `wire`, `transport`, `service`, `block_server` and `lookup`, and
    the client type `ClusterBlockStore`.
16. **One server builds the sealed file and the others copy it** (section 8). I
    recommended this in discussion and you did not answer it directly. The alternative
    is that each server builds its own file and the copies are compared by a checksum
    over the uncompressed contents, which saves the transfer but lets the files differ.

## Implementation notes

Steps 1 to 7 follow the plan, with your answers above. Where the code goes beyond the
plan or differs from it, first for steps 1 to 5:

1. **`Service::handle` takes an `Envelope`**: the sender, the request id and the
   message. The plan's signature had no request id, but a reply must repeat it.
   `Outbox::reply(&envelope, message)` does that.
2. **`Endpoint` has `is_closed`**, so the runner can tell a closed endpoint from a
   timeout. On `LocalNetwork`, `close(id)` removes the endpoint's sender, and its
   receiver then reports that it is closed.
3. **The runner ticks on a schedule**: once at the start, then whenever `tick_interval`
   has passed since the last tick, even while messages keep arriving. The plan ticked
   only after `tick_interval` of silence, so a busy service would never notice a
   timeout. `tick_interval` is an argument of `service::run` and
   `LocalNetwork::spawn`, not a config field. `max_frame` is the constant
   `wire::MAX_FRAME`.
4. **Heartbeats came early.** `heartbeat_interval` is in `BlockServerConfig` (default
   1 second). It is also how often a server repeats `RegisterServer` until the lookup
   service answers `ServerRegistered`. Step 4 needed this: the lookup service does not
   journal its servers, so after a restart it learns of them again. A heartbeat from a
   server it does not know is answered with a new message, `Reregister`, and the server
   registers again. Only servers heard from within `heartbeat_timeout` get new blocks.
5. **`LookupConfig` has `sync_journal`** (default on), like the servers'
   `sync_writes`. Tests turn it off.
6. **The allocation checksum covers the whole 128-bit alloc_id**, block id included,
   then the length and the bytes. The plan said "the entry's id", and the entry stores
   only `(client_id, seq)`. Including the block id means an allocation sent to the
   wrong block fails its checksum. The entry layout is unchanged.
7. **A full report starts the seal at once.** The lookup service journals
   `SealStarted`, marks the block `Sealing`, takes it out of the pool and sends the
   freeze, as in steps 1 and 2 of section 8.
8. **`Rejected(Full)` counts as full.** If any server refuses a write with `Full`, the
   client reports the block as full, not as failed, so the block is sealed. It is full
   on that server, so waiting would not help.
9. **A `failed` block is passed over only if the pool has another.** With
   `open_pool_size` 1 the client is given the same block again, and its next attempt
   may fail the same way.
   `NoServers` is the reply only when the pool is empty and too few servers are alive
   to refill it. While the pool holds blocks, they are handed out even if their
   servers have since gone quiet. (Since then, the client waits `NoServers` out within
   its retry budget: `docs/load-findings-plan.md`, section 5.)
10. **Retries within an attempt.** The client sends each request again, every
    `request_timeout`, to servers that have not answered, up to `max_attempts` sends.
    Only then does a write give up on the block, and it tries at most `max_attempts`
    blocks. The plan sent once per block. This is safe because `WriteTo` and
    `NewBlock` are repeatable, and it keeps one lost frame from moving the client to
    another block. A refusal from any server ends the attempt at once.
11. **Reads.** Each pass tries every server in the set once, starting at a different
    one each read. The second pass follows a fresh `Locate`. If every server says
    `NotFound` the result is `NotFound`. If only some do and the rest are silent, it is
    `Unavailable`.
12. **The client caches what it writes**, not only what it reads, and registers on its
    first write. A cache entry costs its length plus 64 bytes, so empty allocations
    count. Sequence numbers are counted per block and kept after the client moves on,
    so a block handed out again carries on from where the client left it.
13. **Ids start at 1**, for blocks and clients.
14. **A frame whose header names a sender other than the one it came from is
    dropped.** On both networks the two always agree.
15. **Startup of a block server.** An open file shorter than its header was torn while
    being created, and becomes an empty block again. A file with another block's
    header, or a wrong magic or version, stops the server from starting. The directory
    is not synced after creating a file, since the standard library cannot do that on
    Windows.
16. **`RegisterServer` lists every block in one frame.** That holds about 230,000
    blocks. Sending it in pieces is left for later.
17. **`SimNetwork` is test-only**, since it uses the test generator. It can add a delay
    to one link, which the tests use to fix the order in which frames arrive. Its
    faulty mode drops 1 frame in 40, duplicates 1 in 30, and gives each frame a
    latency of 1 to 6 ms. Services tick every 25 ms of simulated time in tests.
18. **The capacity race is tested in two halves**, because a client blocks for each
    write, so two clients cannot race on one thread. A server-level test delivers the
    two allocations to two servers in opposite orders. A client-level test fills a
    block on one server only, and checks that the client moves on and ends with one id
    that every server holds.
19. **Test sizes.** The B-tree model test runs on a simulated cluster with the plan's
    4096 / 6144 / 1024 limits, a faulty network, a cold tree and an 8 KiB client cache,
    for 200 steps per config. At 300 steps and a 2 KiB cache it took 22 seconds,
    nearly all of it rereading the whole tree after every flush.
20. **New messages**: `Ping` and `Pong` (the echo test and probes), `ServerRegistered`
    and `Reregister`.

And for steps 6 and 7:

21. **New files**: `src/wire/runs.rs` (id lists as runs, sent in pieces),
    `src/wire/chunk.rs` (the chunk layout and the codec, which the client needs too),
    and `src/cluster_tests.rs` (the seal protocol, repair and the model test with
    faults). `src/block_server/seal.rs` and `src/lookup/seal.rs` hold the two sides of
    sealing and repair.
22. **Long lists go in pieces with a fingerprint.** A server's `Frozen` answer and the
    lookup service's `Build` are pushed as several frames. Each frame carries its
    offset, the whole list's length and a checksum of the whole list. The receiver
    gathers the pieces in any order, and a piece of a different list throws away what
    it has gathered. Bulk data is pulled by whoever needs it. `FetchAllocations` asks
    for up to 4096 ids, and the answer holds as many as fit in a frame. `ReadSealed`
    asks for one piece of a sealed file at a time. In tests the pieces are tiny (3
    runs, 4 ids, 300 and 200 bytes), so every multi-piece path runs.
23. **Frozen is kept in the file.** Bit 0 of the open file's reserved header field marks
    the block frozen. It is written when the block is frozen, and synced if
    `sync_writes` is on. Otherwise a server restarted after the freeze would take new
    allocations, after the union was decided without them. A `Freeze` for a block the
    server never created creates it, empty and frozen, so a late `NewBlock` cannot open
    it. A repeated write to a frozen block is answered with `full` set, so the client
    moves on.
24. **The builder gathers what it lacks into its frozen file.** It checks each fetched
    allocation's checksum, appends it to the open file, past the hard limit if need be,
    and writes the sealed file from that file. The sealed file holds exactly the final
    contents, and anything else in the frozen file is left out.
25. **The builder's sources.** `Build` names the servers that listed their ids, most ids
    first. The builder asks each in turn for the ids it still lacks, and moves past a
    silent source after three tries. It answers `BuildFailed` when no source has an
    id. The lookup service then starts the seal again, preferring another builder. A
    `Freeze` cancels a server's build of that block.
26. **Build attempts.** Each start of a seal has an attempt number, carried by `Build`,
    `Built` and `BuildFailed`, so a late answer from an earlier attempt is ignored.
27. **Copying and repair are one pass.** Once the sealed version is journaled, every
    `retry_interval` the lookup service sends `Fetch`:
    - to each live member of the set that does not hold the sealed version;
    - for each lost member, to a live server outside the set, chosen in rotation.
      That server takes the lost one's place when it answers `Fetched`, which is
      journaled as `ServerReplaced`.

    Holders are journaled as `CopyHeld` and `CopyLost`. New settings:
    `LookupConfig::retry_interval` and `BlockServerConfig::retry_interval`, each 1
    second by default.
28. **Who is lost.** A server is lost once it has not been heard from for
    `heartbeat_timeout`. For a server not heard from since the lookup service started,
    that counts from the start, so a restart does not make every server look lost.
    When a server becomes lost, its open blocks are sealed and its sealed blocks
    repaired.
29. **A returning server's registration is checked against the journal:**
    - a sealed copy of the journaled version is recorded;
    - another version, an open file or no file gets it a `Fetch`, through repair;
    - a block whose set it is no longer in gets `Drop`.

    A block the journal does not know is never dropped, in case the journal is what
    was lost. An open block it lacks is left alone: a client's `NewBlock` creates it
    again, and the seal's union covers what was lost.
30. **A block server's startup**, extended:
    - `.build` and `.fetch` files are deleted;
    - a sealed file that fails its checksum is renamed `.corrupt` and ignored;
    - a block with both an open and a sealed file is sealed, and its open file is
      deleted.

    (Since changed: startup reads and checks only each sealed file's metadata, and a
    scrub on the disk worker reads each file whole afterwards and sets aside one that
    fails. See `docs/load-findings-plan.md`, section 4 and its Implementation notes.)
31. **Reads of sealed blocks.** With `neighbours` on, the server sends the chunk as
    stored without opening it. The client checks its checksum and finds the allocation
    in it. With `neighbours` off, the server checks the chunk and sends the one
    allocation. A chunk that fails its checksum is sent as it is either way, so that
    the client reports `Corrupt` rather than `NotFound`. A sealed file is opened at its
    first read and kept open. (Since bounded: see "After the build: a bound on open
    sealed files" below.)
32. **The client caches every allocation in a chunk.** Neighbours are marked.
    `ClientStats` counts `neighbours_received`, and `neighbours_used`: the first read
    of a marked allocation. In the test that walks a sealed B-tree, neighbours cut the
    reads that reached a server from 183 to 45.
33. **`max_open_age` counts from creation.** For a block the server recovered at
    startup, it counts from the server's first tick after that, since a service never
    reads a clock. A server asks again every `retry_interval` until the block is
    frozen.
34. **Size limits.** `chunk_size` and `max_allocation` must each be at most
    `MAX_PAYLOAD - 64`, so that a chunk always fits in one reply.
35. **Test sizes, again.** The B-tree model test on the cluster uses 512-byte chunks.
    With the default 32 KiB, each 4 KiB block was one chunk, every read shipped it
    whole, and the test took 44 seconds instead of 7.
36. **The model test with faults** runs 8 seeds of 20 rounds, on 4 servers with
    replication 3. Each round may stop or restart a server, with up to two down at
    once, and may restart the lookup service part way through the seals and repairs
    the round set off. Writes may fail with `Unavailable` while too few servers are
    up, or a stopped one is not yet seen as lost. Reads must not fail. After every
    round, each key that was returned reads back from every running server in its
    block's current set.

Three reviews of the finished code found the defects that items 37 to 43 fix: each
review after the first checked the round of fixes before it. Each fix has a test, in
`src/cluster_tests.rs`, `src/block_server/tests.rs` or `src/cluster_tests/by_hand.rs`,
which drives the handlers directly to deliver messages late, repeated or out of
order. Undoing any one fix makes its test fail: each of 48 such changes was tried.

37. **Every allocation sealed is checked.** The builder checks its own copies against
    their checksums as it writes the sealed file, and a source checks each one it
    sends. A damaged copy is taken out of its block's index, so the block stops
    listing it, and counts as missing. The builder fetches a damaged copy of its own
    again from its sources, for at most three rounds. If every copy of an orphan is
    damaged, the build fails, and the next attempt's freeze no longer lists it, so the
    seal finishes without it. A client's read of an open block is unchanged: the
    server sends the stored checksum, and the client checks it and asks another
    server. A block in which damage was found is marked incomplete (item 41).
38. **Ordering stamps.**
    - **The stamp.** The lookup service sends `Freeze`, `Fetch` and `Drop` with a
      stamp as the request id. A stamp is larger than any issued before, and is
      derived from the time (milliseconds × 2^16), so it keeps growing across a
      restart of the service.
    - **Old requests are ignored.** A block server acts on one of these only if its
      stamp is at least the last it acted on for that block, so a late `Drop` cannot
      delete a copy that a later `Fetch` asked for.
    - **Old replies are ignored.** `Fetched` and `AlreadySealed` echo the stamp. The
      lookup service ignores one stamped before the server last registered, or before
      the last `Drop` it sent that server for the block. So a reply from before a
      restart or a drop cannot record a copy the server has since lost.
39. **A source without the file is reported.** A copying server that gets `NotFound`
    for a `ReadSealed` stops the copy and sends the lookup service `FetchFailed`, a
    new message. The source stops counting as a holder (`CopyLost`). The next repair
    pass names another holder, and sends `Fetch` to the source itself, which answers
    `Fetched` at once if it does hold the version. If no live holder is left, the block
    is sealed again (item 41), and a source that holds the version answers the freeze
    with `AlreadySealed`. A copy under way carries on from where it is when a later
    `Fetch` names another source for the same version.

    A server that fails to read its own sealed file checks the whole file. If the
    file is gone or its contents fail, the server renames it `.corrupt` and stops
    offering that version, so it cannot keep winning adoption with a file nobody can
    copy. Any other error, such as a file another program holds or too many open
    files, may pass: the file is kept and the read goes unanswered, so the copier
    asks again and then gives up, and the source is not reported as lacking the
    file. Reporting it would start the second seal it would then win again.
    (Since then, a server that sets a file aside also registers again, so that the
    lookup service has the copy repaired: `docs/load-findings-plan.md`, section 4's
    Implementation notes.)

    A copy whose source stays silent through three resends gives up and removes its
    `.fetch` file. If the copy is still wanted, the lookup service's next `Fetch`
    starts it again from a live holder.
40. **Replacements.**
    - **One per lost member.** A server already taking one lost member's place is not
      offered for another member of the same block.
    - **Cancelled when the member returns.** A replacement whose member is no longer
      lost is forgotten, and the server copying in its place is told to drop the
      copy. A `Fetched` from it then records nothing.
41. **Sealing again.** If every server holding a sealed version is lost before the
    other members have copied it, the block is sealed again. `SealStarted` is
    journaled for the sealed block, and the seal runs from the freeze. The block
    keeps the version sealed before (`previous`), through replay too.
    - **Who may decide it.** The seal may decide only with a list its server reports
      complete. A version was sealed before, so the lost holders' copies hold every
      acknowledged allocation, and a list the server knows may lack some must not
      replace them. Until a complete list arrives the seal keeps asking, and the
      first complete list after the timeout decides at once. A first seal decides
      with any list, as before, and never on one list alone before its timeout.
      "Complete" means the server has found no loss, not that none happened (see
      `sync_writes` in 44).
    - **The incomplete flag.** `Frozen` carries `complete`, from bit 1 of the open
      file's flags. The bit is never cleared, and is set:
      - when a freeze creates a block the server does not have;
      - when `NewBlock` creates a block that may have existed before: one that
        arrives before the server's first registration, or whose id is below the
        cut-off;
      - when recovery cuts anything from the file, torn appends included, since a
        torn append cannot be told from a damaged length field. A file torn before
        its header was whole is recreated incomplete;
      - when a checked read finds a damaged allocation.

      A block created incomplete has the bit in its header's first write, so no
      crash leaves it without the bit. The cost: a member that crashed in the middle
      of a write cannot decide a second seal alone.
    - **The cut-off.** `ServerRegistered` carries `existing_below`, the lookup
      service's next block id: every block below it was created before. A server
      keeps the cut-off from its directory's first registration in a file,
      `existing_below`, so it survives restarts but not a wiped directory. A
      server whose directory was wiped, recreating a pool block for the next client,
      reports it incomplete.
    - **Registration answers belong to a run.** A server's request ids start from
      the time its run started (milliseconds × 2^20), and it accepts
      `ServerRegistered` only in answer to a registration this run sent. A delayed
      answer from before a restart cannot set the cut-off or mark it registered.
    - **A holder that returns.** A lost holder that comes back during this seal
      answers the freeze with `AlreadySealed`, or registers listing its file. Either
      way its file is adopted and the seal ends.
    - **A late copy of the old version.** Servers copying the version sealed before,
      members or replacements for lost members, are not stopped. One that finishes
      during this seal, by `Fetched` or by registering with it, is adopted, and the
      seal ends with its copy. A server outside the set first takes the place
      (`ServerReplaced`) of the member it was replacing, or, if this service has
      restarted since and no longer knows, of any lost member. With no lost member
      to replace, it is told to drop the copy.
    - **Old copies are stopped.** A `Freeze` cancels any copy under way on that
      server.
42. **Lists are bounded.**
    - **The limit.** A `Frozen` or `Build` list may hold at most `MAX_LIST_IDS`
      (2^24) ids. A longer one never completes, and a piece claiming more runs than
      that is rejected when it is decoded.
    - **No space before data.** No space is reserved for a list before its pieces
      arrive, and the lookup service merges lists run by run, never id by id.
    - **A config rule.** `BlockServerConfig::validate` requires `hard_limit / 16 <=
      MAX_LIST_IDS / 4`, which keeps the hard limit at 64 MiB or less, so the union of
      four full lists fits.
43. **Smaller fixes.**
    - `Drop` removes a copy's `.fetch` file at once.
    - A server seen as lost that sends a heartbeat is told `Reregister`, so what it
      holds is compared with the journal and it is told to drop the blocks it was
      replaced in.
    - The test that restarts the lookup service during a seal now asserts that its
      stops land in each phase: freezing or building, copying, and copied.
44. **Not done:**
    - A seal waits the whole `seal_timeout` for a server already known to be lost.
    - A seal that no server answers keeps asking forever.
    - The journal is never compacted.
    - Building and copying read and write whole files in the handler (assumption 12).
    - A sealed file stays open once read, so a server with thousands of sealed blocks
      holds thousands of file handles.
    - A server that is lost has every open block in its sets sealed, including pool
      blocks no client has written to, which seal empty.
    - A block server forgets its stamps when it restarts, so a `Drop` or `Fetch`
      delayed across that restart can still act. Stamps keep growing across a
      restart of the lookup service only while the clock moves forward.
    - A sealed file damaged after its server started still counts as held. A
      copier's check of the whole file fails, and the next repair pass asks the
      same source again.
    - Damage that a client's read finds in an open block stays in the index. Only
      the seal's checks take it out.
    - A seal whose union holds more than `MAX_LIST_IDS` ids never builds. That needs
      more than four full lists of near-empty allocations.
    - With `sync_writes` off, a crash can lose acknowledged allocations from the end
      of an open file without leaving damage, so the block still reports complete.
    - The cut-off notices only a wiped directory. A server that loses one open file
      but keeps the rest of its directory recreates that block complete. That trades
      safety in this rare case for second seals that can still decide after a
      restart.
    - Two runs of a block server that start in the same millisecond share their
      request ids, so a delayed `ServerRegistered` from the first is accepted by the
      second.
    - A copy that gives up starts again from the beginning.
    - A pool block that no client wrote to, and that a lost server's seal created on
      every member by a freeze, is incomplete everywhere. If its builder is lost
      before anyone copies, its second seal waits in `Sealing`; it holds no
      allocations.
    - A first seal still decides on its timeout with whatever lists arrived, complete
      or not, as the plan has it.
    - A second seal for which no complete list ever arrives, and no holder returns,
      waits in `Sealing` for good. Before the reviews such a block stayed `Sealed`;
      now it waits in `Sealing`.


### After the build: a bound on open sealed files

Added on 18 November 2026, after the throughput plan's load tool found the problem
(`docs/service-throughput-plan.md`, Implementation notes, "a block server keeps a
file open for every sealed block it has read").

- **The problem.** A sealed block opened its file at its first read and kept it open
  until the block was replaced or dropped. The server that builds a sealed file
  serves every copy of it, so it held one open file for each block it had sealed, and
  any server held one for each sealed block it had been read from. On Linux, whose
  default limit is 1,024 open files a process, writes failed after about 1,000
  sealed blocks: new block files could not be created.
- **The bound.** `BlockServerConfig::max_open_files`, default 256, is the most sealed
  files a server keeps open between reads. Every read of a sealed file (`Read`,
  `FetchAllocations` and `ReadSealed`) first notes its block in the server's
  `OpenSealed` set, by when it was last read. Past the limit, the file of the block
  read least recently is closed, and the next read of it opens it again. A block
  that is replaced or dropped leaves the set.
- **Open blocks are not counted.** Each keeps its file open for appends. They are
  few: the lookup service's open pool, and the blocks being frozen and sealed.
- **Tests** use `max_open_files: 2` in `tiny_server_config`, so every cluster test
  closes and opens sealed files again. A server test reads, fetches and copies from
  five sealed blocks in turn and checks that no more than two are ever open, and it
  fails if the close is left out. Closing changes no messages, so the cluster
  baseline is unchanged.

Other follow-ups from the same runs are built, as `docs/load-findings-plan.md` plans
them; its Implementation notes say where they differ. Three change this plan's block
services, and the passages above that they change point to it: the builder's
tie-break (one server built every block), sealed files of version 2 with a checksum of
everything read at startup, which leaves the whole-file checksum to a scrub, and a
client that waits out `NoServers` within its retry budget. A server that sets a sealed
file aside, after a scrub or a failed read, now registers again, so that the lost copy
is repaired.
