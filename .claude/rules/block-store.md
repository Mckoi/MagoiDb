---
paths:
  - "src/block_store.rs"
  - "src/block_store/**"
---

# Block store (`src/block_store.rs`)

The lowest layer. It stores immutable blocks of bytes behind the `BlockStore` trait, whose operations are `write`, `read`, `free`, `write_many` and `write_linked`. `write_many` gives one result per block, in order. After a block fails, blocks not yet started get the same error; blocks already under way keep their own results, so an `Ok` can follow an `Err`. The default loops over `write`.

`write_linked` (`docs/single-server-plan.md`, section 7.2) writes `LinkedBlock`s, each with `Link { at, to }`s: the store puts the key block `to` gets, as 16 little-endian bytes, at offset `at` of the block before writing it, so a parent and its children go in one call. A link must name an earlier block and lie inside its own (else a panic). It gives one result per block; after a failure, blocks not yet started are not written, and each gets the error of the first block it links to that failed, else the first failure. The default is the public `write_in_rounds`, which a wrapper can call through its own `write_many`: each round is every block whose links are all written, one `write_many`, and a round with a failure is the last. The cluster client has its own (`.claude/rules/block-services.md`). `block_store/tests.rs` tests the default against an oracle: chains and seeded trees, a failure at every position, and the two panics.

Requirements set by the user:

- Keys are 128-bit. The trait is not limited to `write`, `read` and `free`: operations can be added when a layer needs them, as `write_many` was (`docs/service-throughput-plan.md`, section 7) and `write_linked` (`docs/single-server-plan.md`, section 7.2). `write_linked` fills in keys a block refers to; it changes no stored block.
- **No update operation, by design.** Higher layers change data by writing a new block and repointing their references to the new key. Don't add `update` or in-place mutation.
- Blocks live in main memory for now. Later backends may load them from other sources, such as disk, behind the same trait.

First-iteration choices, open to change as the user's design develops:

- `BlockKey` is opaque and unique per write. It comes from a counter, isn't derived from the content (identical bytes get different keys), and encodes no storage location. Keys are unique only within one store, and a freed key is never reissued.
- `read` returns an owned copy (`Vec<u8>`), not a borrowed slice, so a disk backend can implement it.
- Every operation returns `Result<_, BlockStoreError>`, because future backends can fail on any of them.
- Single-threaded: `write` and `free` take `&mut self`.
- The trait has no generic methods, so it can be used as `dyn BlockStore`.
