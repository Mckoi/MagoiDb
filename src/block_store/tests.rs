//! `write_linked`'s default, `write_in_rounds`, on the memory store: chains, trees, and
//! a failure at every position.

use super::*;
use crate::test_support::Rng;

/// A memory store that notes how many blocks each `write_many` call brings, and fails
/// every block from the `fail_at`th one written on, each with an error of its own.
#[derive(Default)]
struct Rounds {
    inner: MemoryBlockStore,
    rounds: Vec<usize>,
    written: usize,
    fail_at: Option<usize>,
}

/// The error of the block that is the `position`th written, when it fails.
fn injected(position: usize) -> BlockStoreError {
    BlockStoreError::NotFound(BlockKey::from_u128(1_000_000 + position as u128))
}

impl BlockStore for Rounds {
    fn write(&mut self, bytes: &[u8]) -> Result<BlockKey, BlockStoreError> {
        self.write_many(&[bytes]).pop().expect("one result")
    }

    fn write_many(&mut self, blocks: &[&[u8]]) -> Vec<Result<BlockKey, BlockStoreError>> {
        self.rounds.push(blocks.len());
        let mut results = Vec::new();
        for block in blocks {
            let position = self.written;
            self.written += 1;
            results.push(match self.fail_at {
                Some(n) if position >= n => Err(injected(position)),
                _ => self.inner.write(block),
            });
        }
        results
    }

    fn read(&self, key: BlockKey) -> Result<Vec<u8>, BlockStoreError> {
        self.inner.read(key)
    }

    fn free(&mut self, key: BlockKey) -> Result<(), BlockStoreError> {
        self.inner.free(key)
    }
}

/// A block that links to each of `to`: a byte of its own index, 16 bytes for each
/// link, then a few bytes of its own.
fn block(rng: &mut Rng, index: usize, to: &[usize]) -> LinkedBlock {
    let mut bytes = vec![index as u8];
    bytes.resize(1 + 16 * to.len(), 0);
    let own = 1 + rng.below(5) as usize;
    bytes.extend(rng.bytes(own));
    let links = to
        .iter()
        .enumerate()
        .map(|(k, &to)| Link { at: 1 + 16 * k, to })
        .collect();
    LinkedBlock { bytes, links }
}

/// Block `i` links to block `i - 1`.
fn chain(rng: &mut Rng, n: usize) -> Vec<LinkedBlock> {
    (0..n)
        .map(|i| {
            let to: Vec<usize> = if i == 0 { Vec::new() } else { vec![i - 1] };
            block(rng, i, &to)
        })
        .collect()
}

/// A tree written as a flush writes one: leaves first, then each level of branches,
/// each over a run of the level below, with now and then a branch over nothing (one
/// whose children are all stored already).
fn tree(rng: &mut Rng) -> Vec<LinkedBlock> {
    let mut blocks = Vec::new();
    let mut level: Vec<usize> = (0..1 + rng.below(8) as usize).collect();
    for &i in &level {
        blocks.push(block(rng, i, &[]));
    }
    while level.len() > 1 {
        let mut next = Vec::new();
        let mut rest = &level[..];
        while !rest.is_empty() {
            let take = (1 + rng.below(4) as usize).min(rest.len());
            let i = blocks.len();
            blocks.push(block(rng, i, &rest[..take]));
            next.push(i);
            rest = &rest[take..];
            if rng.below(4) == 0 {
                let i = blocks.len();
                blocks.push(block(rng, i, &[]));
            }
        }
        level = next;
    }
    blocks
}

/// The round each block is written in: one after the last of those it links to.
fn depths(blocks: &[LinkedBlock]) -> Vec<usize> {
    let mut depth: Vec<usize> = Vec::new();
    for block in blocks {
        let d = block
            .links
            .iter()
            .map(|l| depth[l.to] + 1)
            .max()
            .unwrap_or(0);
        depth.push(d);
    }
    depth
}

/// What `write_in_rounds` should give for `blocks` when the `fail_at`th block written
/// fails: the rounds by depth, each in order; every block of the failing round after
/// it fails with its own error; later rounds are not sent, and their blocks take the
/// error of the first block they link to that failed, else the first failure.
fn expected(
    blocks: &[LinkedBlock],
    fail_at: Option<usize>,
) -> (Vec<Result<(), BlockStoreError>>, Vec<usize>) {
    let depth = depths(blocks);
    let mut order: Vec<usize> = (0..blocks.len()).collect();
    order.sort_by_key(|&i| (depth[i], i));
    let top = depth.iter().copied().max().unwrap_or(0);
    let mut rounds: Vec<usize> = (0..=top)
        .map(|d| depth.iter().filter(|&&x| x == d).count())
        .collect();
    let mut results: Vec<Option<Result<(), BlockStoreError>>> = vec![None; blocks.len()];
    let failing_round = fail_at.and_then(|n| order.get(n).map(|&i| depth[i]));
    for (position, &i) in order.iter().enumerate() {
        if failing_round.is_some_and(|r| depth[i] > r) {
            break;
        }
        results[i] = Some(match fail_at {
            Some(n) if position >= n => Err(injected(position)),
            _ => Ok(()),
        });
    }
    if let Some(r) = failing_round {
        rounds.truncate(r + 1);
        let first = injected(fail_at.unwrap());
        for i in 0..blocks.len() {
            if results[i].is_none() {
                let linked = blocks[i].links.iter().find_map(|l| match &results[l.to] {
                    Some(Err(err)) => Some(err.clone()),
                    _ => None,
                });
                results[i] = Some(Err(linked.unwrap_or_else(|| first.clone())));
            }
        }
    }
    (results.into_iter().map(Option::unwrap).collect(), rounds)
}

/// Writes `blocks` with `fail_at`, and checks the results and rounds against
/// [`expected`], and every block stored against its bytes with its links' keys in.
fn check(blocks: &[LinkedBlock], fail_at: Option<usize>) {
    let mut store = Rounds {
        fail_at,
        ..Rounds::default()
    };
    let mut written = blocks.to_vec();
    let results = write_in_rounds(&mut store, &mut written);
    let (want, rounds) = expected(blocks, fail_at);
    let got: Vec<Result<(), BlockStoreError>> = results
        .iter()
        .map(|r| r.as_ref().map(|_| ()).map_err(Clone::clone))
        .collect();
    assert_eq!(got, want, "fail_at {fail_at:?}");
    assert_eq!(store.rounds, rounds, "fail_at {fail_at:?}");
    for (i, result) in results.iter().enumerate() {
        let Ok(key) = result else { continue };
        let mut bytes = blocks[i].bytes.clone();
        for link in &blocks[i].links {
            let Ok(to) = results[link.to] else {
                panic!(
                    "block {i} is stored, and links to block {} that failed",
                    link.to
                );
            };
            bytes[link.at..link.at + 16].copy_from_slice(&to.as_u128().to_le_bytes());
        }
        assert_eq!(store.read(*key).unwrap(), bytes, "block {i}");
    }
}

#[test]
fn blocks_without_links_go_in_one_write_many() {
    let mut rng = Rng::new(1);
    let blocks: Vec<LinkedBlock> = (0..5).map(|i| block(&mut rng, i, &[])).collect();
    let mut store = Rounds::default();
    let keys: Vec<BlockKey> = write_in_rounds(&mut store, &mut blocks.clone())
        .into_iter()
        .map(Result::unwrap)
        .collect();
    assert_eq!(store.rounds, [5]);
    let mut plain = MemoryBlockStore::new();
    let slices: Vec<&[u8]> = blocks.iter().map(|b| b.bytes.as_slice()).collect();
    let want: Vec<BlockKey> = plain
        .write_many(&slices)
        .into_iter()
        .map(Result::unwrap)
        .collect();
    assert_eq!(keys, want);
    assert!(write_in_rounds(&mut store, &mut []).is_empty());
}

#[test]
fn a_chain_is_a_round_for_each_block_and_fails_at_every_position() {
    let mut rng = Rng::new(2);
    let blocks = chain(&mut rng, 6);
    check(&blocks, None);
    for n in 0..=blocks.len() {
        check(&blocks, Some(n));
    }
}

#[test]
fn trees_are_written_a_level_at_a_time_and_fail_at_every_position() {
    let mut rng = Rng::new(3);
    for _ in 0..40 {
        let blocks = tree(&mut rng);
        check(&blocks, None);
        for n in 0..=blocks.len() {
            check(&blocks, Some(n));
        }
    }
}

#[test]
#[should_panic(expected = "a link must name an earlier block")]
fn a_link_to_a_later_block_panics() {
    let mut blocks = vec![
        LinkedBlock {
            bytes: vec![0; 16],
            links: vec![Link { at: 0, to: 1 }],
        },
        LinkedBlock {
            bytes: vec![1],
            links: Vec::new(),
        },
    ];
    write_in_rounds(&mut MemoryBlockStore::new(), &mut blocks);
}

#[test]
#[should_panic(expected = "16 bytes inside its own")]
fn a_link_past_its_block_panics() {
    let mut blocks = vec![
        LinkedBlock {
            bytes: vec![0],
            links: Vec::new(),
        },
        LinkedBlock {
            bytes: vec![0; 20],
            links: vec![Link { at: 5, to: 0 }],
        },
    ];
    write_in_rounds(&mut MemoryBlockStore::new(), &mut blocks);
}
