---
paths:
  - "src/block_store.rs"
  - "src/block_store/**"
---

# Block store (`src/block_store.rs`)

The lowest layer. It stores immutable blocks of bytes behind the `BlockStore` trait, whose operations are `write`, `read`, `free` and `write_many`. `write_many` gives one result per block, in order. After a block fails, blocks not yet started get the same error; blocks already under way keep their own results, so an `Ok` can follow an `Err`. The default loops over `write`.

Requirements set by the user:

- Keys are 128-bit. The trait is not limited to `write`, `read` and `free`: operations can be added when a layer needs them, as `write_many` was (`docs/service-throughput-plan.md`, section 7).
- **No update operation, by design.** Higher layers change data by writing a new block and repointing their references to the new key. Don't add `update` or in-place mutation.
- Blocks live in main memory for now. Later backends may load them from other sources, such as disk, behind the same trait.

First-iteration choices, open to change as the user's design develops:

- `BlockKey` is opaque and unique per write. It comes from a counter, isn't derived from the content (identical bytes get different keys), and encodes no storage location. Keys are unique only within one store, and a freed key is never reissued.
- `read` returns an owned copy (`Vec<u8>`), not a borrowed slice, so a disk backend can implement it.
- Every operation returns `Result<_, BlockStoreError>`, because future backends can fail on any of them.
- Single-threaded: `write` and `free` take `&mut self`.
- The trait has no generic methods, so it can be used as `dyn BlockStore`.
