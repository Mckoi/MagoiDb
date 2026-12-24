//! The model test with faults, and the recorded baseline.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use super::support::{aging, tell, wait_until_sealed, write_some};
use crate::block_server::BlockServerConfig;
use crate::block_store::{BlockKey, BlockStore, BlockStoreError, ClientConfig};
use crate::lookup::{JOURNAL_FILE, LookupConfig, Record, read_journal};
use crate::test_support::{
    CRASH_ONE_IN, Rng, SimCluster, ask, block_of, locate, read_from, sim_client_config,
    sim_lookup_config, single_lookup_config, tiny_server_config,
};
use crate::transport::sim::{START, SimConfig, SimEndpoint};
use crate::wire::runs::{pieces, runs_from_ids};
use crate::wire::{AllocId, BlockState, Message, NodeId, Time};

/// The model test of the block services: rounds of writes and reads on a network that
/// drops, delays, duplicates and reorders frames, while servers stop and restart, up
/// to two of the four at a time, and the lookup service restarts part way through the
/// seals and repairs a round sets off. Every service also crashes now and then, losing
/// the unsynced tails of its files or keeping them, and starts again at once.
/// Meanwhile some keys are given up, and the lookup service is asked to rewrite or delete
/// the blocks that held them.
/// After every round, each key that a write returned and that was not given up reads back
/// the same bytes from every running server in its block's set, whether the block is open,
/// being sealed, sealed or being rewritten.
#[test]
fn the_model_with_faults() {
    let mut rounds_with_two_down = 0;
    let (mut rewritten, mut freed) = (0, 0);
    for seed in 0..8u64 {
        let server = tiny_server_config();
        let mut sim = SimConfig::crashing(seed, CRASH_ONE_IN);
        if seed % 2 == 1 {
            // Odd seeds: syncs that take about a frame's latency, so that frames are
            // handled while a sync is in flight.
            sim.max_sync = Duration::from_millis(8);
        }
        let mut c = SimCluster::new(
            &format!("model_faults_{seed}"),
            sim,
            4,
            server,
            in_groups(sim_lookup_config()),
        );
        let mut writes = Vec::new();
        let mut store = c.client(ClientConfig {
            cache_budget: 0,
            ..sim_client_config()
        });
        let probe = c.endpoint();
        let mut rng = Rng::new(seed ^ 0xfa);
        let mut model: BTreeMap<u128, Vec<u8>> = BTreeMap::new();
        let mut down: Vec<usize> = Vec::new();
        let mut failed_writes = 0;
        let mut stops = 0;
        let mut lookup_restarts = 0;

        for round in 0..20 {
            let context = format!("seed {seed} round {round}");
            if down.len() < 2 && rng.one_in(3) {
                let up: Vec<usize> = (0..4).filter(|i| !down.contains(i)).collect();
                let i = up[rng.below(up.len() as u64) as usize];
                c.stop_server(i);
                down.push(i);
                stops += 1;
            } else if !down.is_empty() && rng.one_in(2) {
                let i = down.remove(rng.below(down.len() as u64) as usize);
                c.start_server(i);
            }
            if down.len() == 2 {
                rounds_with_two_down += 1;
            }
            let group = 1 + round % 2;
            store.begin_work(group);
            for _ in 0..6 {
                let bytes = rng.bytes_upto(80);
                let began = c.network.now();
                match store.write(&bytes) {
                    Ok(key) => {
                        writes.push((began, group, block_of(key)));
                        assert!(model.insert(key.as_u128(), bytes).is_none(), "{context}");
                    }
                    // Allowed while a server is down and not yet seen as lost.
                    Err(BlockStoreError::Unavailable) => failed_writes += 1,
                    Err(err) => panic!("write: {err}: {context}"),
                }
            }
            for _ in 0..6 {
                if model.is_empty() {
                    break;
                }
                let n = rng.below(model.len() as u64) as usize;
                let (&key, bytes) = model.iter().nth(n).unwrap();
                let got = store.read(BlockKey::from_u128(key));
                assert_eq!(got.as_ref(), Ok(bytes), "read {key:x}: {context}");
            }
            // The rest of the round, with the lookup service perhaps restarting in
            // the middle of seals and repairs.
            let rest = rng.below(2500);
            if rng.one_in(4) {
                let at = rng.below(rest + 1);
                c.network.run_for(Duration::from_millis(at));
                c.stop_lookup();
                c.network.run_for(Duration::from_millis(rng.below(300)));
                c.start_lookup();
                c.network.run_for(Duration::from_millis(rest - at));
                lookup_restarts += 1;
            } else {
                c.network.run_for(Duration::from_millis(rest));
            }
            check_everywhere(&c, &probe, &model, &down, &context);
            give_back(&probe, &mut rng, &mut model, &writes);
        }

        // With every server back, every block ends sealed on every server in its set.
        for i in down.drain(..) {
            c.start_server(i);
        }
        c.network.run_for(Duration::from_secs(5));
        let blocks: BTreeSet<u64> = model
            .keys()
            .map(|&k| block_of(BlockKey::from_u128(k)))
            .collect();
        for &block in &blocks {
            wait_until_sealed(&c, &probe, block);
        }
        check_everywhere(&c, &probe, &model, &[], &format!("seed {seed} end"));
        c.network.run_for(Duration::from_secs(1));
        assert!(
            writes.len() > 50,
            "seed {seed}: only {} writes",
            writes.len()
        );
        assert!(stops > 0, "seed {seed}: no server stopped");
        eprintln!(
            "seed {seed}: {} writes, {stops} stops, {lookup_restarts} lookup restarts, {} kept, {failed_writes} failed, {} blocks, {:?}",
            writes.len(),
            model.len(),
            blocks.len(),
            c.network.stats()
        );
        check_lines(&c, &writes, &format!("seed {seed}"));
        let given = given_back(&c, &format!("seed {seed}"));
        rewritten += given.0;
        freed += given.1;
    }
    assert!(rewritten > 0 && freed > 0);
    eprintln!("{rewritten} blocks rewritten and {freed} freed");
    assert!(rounds_with_two_down > 0);
    eprintln!("{rounds_with_two_down} rounds with two servers down");
}

/// The odds the single-shape run below crashes a service after each step: higher
/// than the partition model test's single runs, since a write is only one step in about seventy here
/// and some crashes must land on one for a write acknowledged before its sync to be
/// caught (`DB_BREAK_HOLD_RULE`).
const CRASH_ONE_IN_SINGLE: u64 = 150;

/// The model test in the single shape: one block server and one copy of each block,
/// with the preset's heartbeat timeout. The server and the lookup service crash at
/// random, losing the unsynced tails of their files or keeping them, and start again
/// at once; the lookup service also restarts part way through rounds. After every
/// round each key a write returned and that was not given up, as in the test above, reads
/// back the same bytes from the server, and at
/// the end every block is sealed. With one copy no other server can hide a lost
/// write.
#[test]
fn the_model_in_the_single_shape() {
    let mut crashes = 0;
    let (mut rewritten, mut freed) = (0, 0);
    for seed in 0..6u64 {
        let server = tiny_server_config();
        let mut sim = SimConfig::crashing(seed, CRASH_ONE_IN_SINGLE);
        if seed % 2 == 1 {
            sim.max_sync = Duration::from_millis(8);
        }
        let mut c = SimCluster::new(
            &format!("model_single_{seed}"),
            sim,
            1,
            server,
            in_groups(single_lookup_config()),
        );
        let mut writes = Vec::new();
        let mut store = c.client(ClientConfig {
            cache_budget: 0,
            ..sim_client_config()
        });
        let probe = c.endpoint();
        let mut rng = Rng::new(seed ^ 0x51);
        let mut model: BTreeMap<u128, Vec<u8>> = BTreeMap::new();
        let mut failed_writes = 0;
        let mut unavailable_reads = 0;
        for round in 0..20 {
            let context = format!("seed {seed} round {round}");
            let group = 1 + round % 2;
            store.begin_work(group);
            for _ in 0..6 {
                let bytes = rng.bytes_upto(80);
                let began = c.network.now();
                match store.write(&bytes) {
                    Ok(key) => {
                        writes.push((began, group, block_of(key)));
                        assert!(model.insert(key.as_u128(), bytes).is_none(), "{context}");
                    }
                    // While the server or the lookup service starts again.
                    Err(BlockStoreError::Unavailable) => failed_writes += 1,
                    Err(err) => panic!("write: {err}: {context}"),
                }
            }
            for _ in 0..6 {
                if model.is_empty() {
                    break;
                }
                let n = rng.below(model.len() as u64) as usize;
                let (&key, bytes) = model.iter().nth(n).unwrap();
                // A read asks each server of the set twice: with one server, a frame
                // dropped each time or a server starting again leaves it `Unavailable`
                // where three servers would have answered. It is asked again; a lost
                // allocation would be `NotFound` every time.
                let mut got = store.read(BlockKey::from_u128(key));
                for _ in 0..5 {
                    if got != Err(BlockStoreError::Unavailable) {
                        break;
                    }
                    unavailable_reads += 1;
                    got = store.read(BlockKey::from_u128(key));
                }
                assert_eq!(got.as_ref(), Ok(bytes), "read {key:x}: {context}");
            }
            let rest = rng.below(2500);
            if rng.one_in(4) {
                let at = rng.below(rest + 1);
                c.network.run_for(Duration::from_millis(at));
                c.stop_lookup();
                c.network.run_for(Duration::from_millis(rng.below(300)));
                c.start_lookup();
                c.network.run_for(Duration::from_millis(rest - at));
            } else {
                c.network.run_for(Duration::from_millis(rest));
            }
            check_everywhere(&c, &probe, &model, &[], &context);
            give_back(&probe, &mut rng, &mut model, &writes);
        }
        c.network.run_for(Duration::from_secs(5));
        let blocks: BTreeSet<u64> = model
            .keys()
            .map(|&k| block_of(BlockKey::from_u128(k)))
            .collect();
        for &block in &blocks {
            wait_until_sealed(&c, &probe, block);
        }
        check_everywhere(&c, &probe, &model, &[], &format!("seed {seed} end"));
        c.network.run_for(Duration::from_secs(1));
        assert!(
            writes.len() > 50,
            "seed {seed}: only {} writes",
            writes.len()
        );
        let stats = c.network.stats();
        crashes += stats.power_losses + stats.process_crashes;
        eprintln!(
            "seed {seed}: {} writes, {} kept, {failed_writes} failed, {unavailable_reads} reads asked again, {} blocks, {stats:?}",
            writes.len(),
            model.len(),
            blocks.len(),
        );
        check_lines(&c, &writes, &format!("seed {seed}"));
        let given = given_back(&c, &format!("seed {seed}"));
        rewritten += given.0;
        freed += given.1;
    }
    assert!(crashes > 0, "no service crashed");
    assert!(rewritten > 0 && freed > 0);
    eprintln!("{rewritten} blocks rewritten and {freed} freed");
}

/// A recorded run, which must go exactly as it did, frame for frame. A change that alters
/// what the services send on purpose records it again. Any other difference is a fault.
#[test]
fn a_cluster_run_matches_the_recorded_baseline() {
    // Sealed blocks read on the servers' threads, as when the baseline was recorded:
    // read workers add frames of their own.
    let config = BlockServerConfig {
        read_workers: 0,
        ..tiny_server_config()
    };
    let mut c = SimCluster::new(
        "baseline",
        SimConfig::faulty(5),
        4,
        config,
        aging(sim_lookup_config()),
    );
    let mut store = c.client(ClientConfig {
        cache_budget: 0,
        ..sim_client_config()
    });
    let written = write_some(&mut store, 40, 80, 5);
    for (key, bytes) in &written {
        assert_eq!(store.read(*key).as_ref(), Ok(bytes));
    }
    c.stop_server(1);
    c.network.run_for(Duration::from_secs(3));
    for (key, bytes) in &written {
        assert_eq!(store.read(*key).as_ref(), Ok(bytes));
    }
    let s = c.network.stats();
    assert_eq!(
        (
            c.network.now().since(START).as_millis(),
            s.sent,
            s.dropped,
            s.duplicated,
            s.delivered
        ),
        (5711, 890, 21, 27, 850)
    );
}

/// Gives up some keys of `model`, now and then every key of a block, and asks for some of
/// the sealed blocks to be rewritten with only what is left. It waits for no answer.
fn give_back(
    probe: &SimEndpoint,
    rng: &mut Rng,
    model: &mut BTreeMap<u128, Vec<u8>>,
    writes: &[(Time, u32, u64)],
) {
    let of = |key: u128| block_of(BlockKey::from_u128(key));
    model.retain(|_, _| !rng.one_in(30));
    let blocks: BTreeSet<u64> = writes.iter().map(|w| w.2).collect();
    if !blocks.is_empty() && rng.one_in(4) {
        let all = *blocks
            .iter()
            .nth(rng.below(blocks.len() as u64) as usize)
            .unwrap();
        model.retain(|&key, _| of(key) != all);
    }
    for block in blocks {
        if rng.one_in(2) {
            continue;
        }
        let kept = (model.keys()).filter(|&&key| of(key) == block);
        let keep = runs_from_ids(kept.map(|&key| AllocId::from_u128(key).local()));
        // A block that was deleted is not located, and there is nothing left of it to ask.
        let Some(BlockState::Sealed { length, checksum }) = state_of(probe, block) else {
            continue;
        };
        for keep in pieces(&keep) {
            let message = Message::Rewrite {
                block_id: block,
                length,
                checksum,
                keep,
            };
            tell(probe, NodeId::LOOKUP, message);
        }
    }
}

/// The block's state, or `None` if the lookup service does not know it.
fn state_of(probe: &SimEndpoint, block_id: u64) -> Option<BlockState> {
    match ask(probe, NodeId::LOOKUP, Message::Locate { block_id }) {
        Message::Located { state, .. } => Some(state),
        Message::NotFound => None,
        other => panic!("unexpected reply {other:?}"),
    }
}

/// How often the journal gives a sealed block a new version, and how many blocks it frees.
/// No server may still have a file of those. The services are stopped.
fn given_back(c: &SimCluster, context: &str) -> (usize, usize) {
    let path = c.dir().join("lookup").join(JOURNAL_FILE);
    let mut versions = BTreeMap::new();
    let mut rewritten = 0;
    let mut freed = BTreeSet::new();
    for record in read_journal(&path).unwrap().0 {
        match record {
            Record::Sealed {
                block_id, length, ..
            } => {
                let before = versions.insert(block_id, length);
                rewritten += usize::from(before.is_some_and(|before| length < before));
            }
            Record::Freed { block_id } => {
                freed.insert(block_id);
            }
            _ => {}
        }
    }
    for i in 0..c.servers.len() {
        for entry in std::fs::read_dir(c.server_dir(i)).unwrap() {
            let name = entry.unwrap().file_name().into_string().unwrap();
            let block = name
                .get(..16)
                .and_then(|id| u64::from_str_radix(id, 16).ok());
            let is_freed = block.is_some_and(|block| freed.contains(&block));
            assert!(!is_freed, "{name} on server {i}: {context}");
        }
    }
    (rewritten, freed.len())
}

/// `lookup` with two groups, blocks sealed after 1.5 seconds, and lines that follow half a
/// second behind.
fn in_groups(lookup: LookupConfig) -> LookupConfig {
    LookupConfig {
        groups: 2,
        max_open_age: Duration::from_millis(1500),
        unfinished_for: Some(Duration::from_millis(500)),
        line_every: Duration::from_millis(200),
        ..lookup
    }
}

/// Checks the two promises of groups and lines against the journal. `writes` holds when
/// each write began, its group and the block that stored it. The block must be of that
/// group, and no line picked before the write began may be above it.
fn check_lines(c: &SimCluster, writes: &[(Time, u32, u64)], context: &str) {
    c.stop_all();
    let mut group_of = BTreeMap::new();
    let mut lines = Vec::new();
    for record in read_journal(&c.dir().join("lookup").join(JOURNAL_FILE))
        .unwrap()
        .0
    {
        match record {
            Record::BlockCreated {
                block_id, group, ..
            } => {
                group_of.insert(block_id, group);
            }
            Record::LinePicked { group, line, at } => lines.push((at, group, line)),
            _ => {}
        }
    }
    for &(began, group, block) in writes {
        assert_eq!(group_of[&block], group, "block {block}: {context}");
        for &(at, of, line) in &lines {
            let below = at < began && of == group && block < line;
            assert!(!below, "block {block} is below line {line}: {context}");
        }
    }
    for group in [1, 2] {
        let last = lines.iter().rev().find(|(_, of, _)| *of == group);
        let written = writes.iter().filter(|w| w.1 == group).map(|w| w.2).max();
        // Every block is sealed by the end, so the line has passed the last one written.
        assert!(
            last.unwrap().2 > written.unwrap(),
            "group {group}: {context}"
        );
    }
}

/// Every key reads back from every running server in its block's current set.
fn check_everywhere(
    c: &SimCluster,
    probe: &SimEndpoint,
    model: &BTreeMap<u128, Vec<u8>>,
    down: &[usize],
    context: &str,
) {
    let down: Vec<NodeId> = down.iter().map(|&i| c.servers[i]).collect();
    let mut sets = BTreeMap::new();
    for (&key, bytes) in model {
        let key = BlockKey::from_u128(key);
        let block = block_of(key);
        let set = sets
            .entry(block)
            .or_insert_with(|| locate(probe, block).0)
            .clone();
        for server in set {
            if down.contains(&server) {
                continue;
            }
            assert_eq!(
                read_from(probe, server, key).as_ref(),
                Some(bytes),
                "{key} on {server}: {context}"
            );
        }
    }
}
