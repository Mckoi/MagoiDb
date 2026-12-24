//! Sealed blocks rewritten with only some of their allocations, and blocks deleted, while
//! servers stop, lose power and copy.

use std::collections::BTreeSet;
use std::time::Duration;

use super::support::{
    Written, cluster_with, index_of, open_file_exists, sealed_file, wait_until_sealed, write_some,
};
use crate::block_store::{BlockKey, BlockStore, BlockStoreError, ClientConfig};
use crate::lookup::LookupConfig;
use crate::test_support::{
    SimCluster, ask, block_of, locate, read_from, sim_client_config, sim_lookup_config,
    single_lookup_config, tiny_server_config,
};
use crate::transport::Endpoint;
use crate::transport::sim::{Crash, SimConfig, SimEndpoint};
use crate::wire::runs::{Run, pieces, runs_from_ids};
use crate::wire::{
    AllocId, BlockState, Message, NO_GROUP, NodeId, RewriteEnd, decode_frame, encode_frame,
};

/// `lookup` with lines that pass a block a second after it was created.
fn lined(lookup: LookupConfig) -> LookupConfig {
    LookupConfig {
        max_open_age: Duration::from_millis(500),
        unfinished_for: Some(Duration::from_millis(500)),
        line_every: Duration::from_millis(100),
        ..lookup
    }
}

/// A cluster of `servers` with three copies of each block, and what was written to one
/// block that is now sealed and below the line.
fn cluster_of(name: &str, servers: usize) -> (SimCluster, SimEndpoint, Written) {
    let lookup = lined(sim_lookup_config());
    let server = tiny_server_config();
    filled(SimCluster::new(
        name,
        SimConfig::default(),
        servers,
        server,
        lookup,
    ))
}

fn cluster(name: &str) -> (SimCluster, SimEndpoint, Written) {
    cluster_of(name, 3)
}

/// The same in the single shape, where each block has one copy.
fn single(name: &str) -> (SimCluster, SimEndpoint, Written) {
    let lookup = lined(single_lookup_config());
    let server = tiny_server_config();
    filled(SimCluster::new(
        name,
        SimConfig::default(),
        1,
        server,
        lookup,
    ))
}

/// Writes for group 1, and keeps what went to the first block.
fn filled(mut c: SimCluster) -> (SimCluster, SimEndpoint, Written) {
    let mut store = c.client(sim_client_config());
    store.begin_work(1);
    let mut written = write_some(&mut store, 24, 60, 1);
    let block = block_of(written[0].0);
    written.retain(|(key, _)| block_of(*key) == block);
    assert!(written.len() > 6, "{} in block {block}", written.len());
    let probe = c.endpoint();
    wait_until_sealed(&c, &probe, block);
    // Until the line has passed it.
    c.network.run_for(Duration::from_secs(1));
    (c, probe, written)
}

/// The runs that hold the ids of `keys`, all of one block.
fn runs_of<'a>(keys: impl IntoIterator<Item = &'a (BlockKey, Vec<u8>)>) -> Vec<Run> {
    let ids: BTreeSet<u64> = keys
        .into_iter()
        .map(|(key, _)| AllocId::from_u128(key.as_u128()).local())
        .collect();
    runs_from_ids(ids)
}

fn version(probe: &SimEndpoint, block_id: u64) -> (u64, u32) {
    match locate(probe, block_id).1 {
        BlockState::Sealed { length, checksum } => (length, checksum),
        other => panic!("block {block_id} is {other:?}"),
    }
}

/// Asks the lookup service to rewrite the version `version` of a block, without waiting.
fn send_rewrite(probe: &SimEndpoint, block_id: u64, (length, checksum): (u64, u32), keep: &[Run]) {
    for keep in pieces(keep) {
        let message = Message::Rewrite {
            block_id,
            length,
            checksum,
            keep,
        };
        probe.send(NodeId::LOOKUP, encode_frame(1 << 42, probe.id(), &message));
    }
}

/// The answer to a rewrite sent before, if it comes within `wait`.
fn rewrite_end(probe: &SimEndpoint, wait: Duration) -> Option<RewriteEnd> {
    let until = probe.now().after(wait);
    while probe.now() < until {
        if let Some((_, frame)) = probe.recv(until.since(probe.now()))
            && let Message::RewriteEnded { end, .. } = decode_frame(&frame).unwrap().message
        {
            return Some(end);
        }
    }
    None
}

/// Has the block rewritten as it is now, and returns how that ended. It asks again until
/// there is an answer, as the sweeper does.
fn rewrite(probe: &SimEndpoint, block_id: u64, keep: &[Run]) -> RewriteEnd {
    let version = version(probe, block_id);
    for _ in 0..20 {
        send_rewrite(probe, block_id, version, keep);
        if let Some(end) = rewrite_end(probe, Duration::from_secs(1)) {
            return end;
        }
    }
    panic!("the rewrite of block {block_id} was never answered");
}

/// Splits what was written into every other allocation, and the rest.
fn halves(written: &Written) -> (Written, Written) {
    let (keep, drop): (Vec<_>, Vec<_>) =
        (written.iter().cloned().enumerate()).partition(|(i, _)| i % 2 == 0);
    let plain = |list: Vec<(usize, _)>| list.into_iter().map(|(_, w)| w).collect();
    (plain(keep), plain(drop))
}

/// Waits until every server of the block's set has the version on record, and checks that
/// it holds `kept` and nothing of `gone`.
fn assert_holds_only(c: &SimCluster, probe: &SimEndpoint, kept: &Written, gone: &Written) {
    let block = block_of(kept[0].0);
    wait_until_sealed(c, probe, block);
    for server in locate(probe, block).0 {
        for (key, bytes) in kept {
            let got = read_from(probe, server, *key);
            assert_eq!(got.as_ref(), Some(bytes), "{key} on {server}");
        }
        for (key, _) in gone {
            assert_eq!(read_from(probe, server, *key), None, "{key} on {server}");
        }
    }
}

/// Checks that `written` reads back with a client that has no cache.
fn assert_reads(c: &mut SimCluster, written: &Written) {
    let store = c.client(ClientConfig {
        cache_budget: 0,
        ..sim_client_config()
    });
    for (key, bytes) in written {
        assert_eq!(store.read(*key).as_ref(), Ok(bytes), "{key}");
    }
}

/// The names of the files in every block server's directory that belong to `block`.
fn files_of(c: &SimCluster, block: u64) -> Vec<String> {
    let prefix = format!("{block:016x}");
    let mut found = Vec::new();
    for i in 0..c.servers.len() {
        for entry in std::fs::read_dir(c.server_dir(i)).unwrap() {
            let name = entry.unwrap().file_name().into_string().unwrap();
            if name.starts_with(&prefix) {
                found.push(format!("{i}/{name}"));
            }
        }
    }
    found
}

#[test]
fn a_rewritten_block_holds_what_was_kept_and_nothing_else_on_every_server() {
    for (mut c, probe, written) in [cluster("rewrite_three"), single("rewrite_single")] {
        let block = block_of(written[0].0);
        let before = version(&probe, block);
        let (kept, gone) = halves(&written);
        let end = rewrite(&probe, block, &runs_of(&kept));
        let after = version(&probe, block);
        assert_eq!(
            end,
            RewriteEnd::Sealed {
                length: after.0,
                checksum: after.1
            }
        );
        assert!(after.0 < before.0, "{before:?} became {after:?}");
        assert_holds_only(&c, &probe, &kept, &gone);
        assert_reads(&mut c, &kept);
        // Nothing is left over of the work, and a request for the old version changes nothing.
        assert_eq!(files_of(&c, block).len(), c.servers.len());
        send_rewrite(&probe, block, before, &runs_of(&kept[..1].to_vec()));
        let again = rewrite_end(&probe, Duration::from_secs(1));
        assert_eq!(again, Some(RewriteEnd::Refused));
        assert_holds_only(&c, &probe, &kept, &gone);

        // It can be done again, and keeping everything leaves the file as it is.
        let (kept, gone) = halves(&kept);
        rewrite(&probe, block, &runs_of(&kept));
        assert_holds_only(&c, &probe, &kept, &gone);
        let same = version(&probe, block);
        rewrite(&probe, block, &runs_of(&kept));
        assert_eq!(version(&probe, block), same);
        assert_holds_only(&c, &probe, &kept, &gone);
    }
}

#[test]
fn a_block_nothing_is_kept_of_is_deleted_for_good() {
    for (mut c, probe, written) in [cluster("free_three"), single("free_single")] {
        let block = block_of(written[0].0);
        let old = version(&probe, block);
        assert_eq!(rewrite(&probe, block, &[]), RewriteEnd::Freed);
        c.network.run_for(Duration::from_millis(500));
        assert_eq!(files_of(&c, block), Vec::<String>::new());
        let gone = |c: &mut SimCluster, probe: &SimEndpoint| {
            let locate = Message::Locate { block_id: block };
            assert_eq!(ask(probe, NodeId::LOOKUP, locate), Message::NotFound);
            let mut store = c.client(ClientConfig {
                cache_budget: 0,
                ..sim_client_config()
            });
            let key = written[0].0;
            assert_eq!(store.read(key), Err(BlockStoreError::NotFound(key)));
            // Its id is not used again.
            store.begin_work(1);
            assert!(block_of(store.write(b"new").unwrap()) > block);
            // A repeated request learns that it was done.
            send_rewrite(probe, block, old, &[]);
            let end = rewrite_end(probe, Duration::from_secs(1));
            assert_eq!(end, Some(RewriteEnd::Freed));
        };
        gone(&mut c, &probe);
        // So it is after everything has started again.
        c.stop_all();
        c.start_lookup();
        for i in 0..c.servers.len() {
            c.start_server(i);
        }
        c.network.run_for(Duration::from_secs(1));
        gone(&mut c, &probe);
        assert_eq!(files_of(&c, block), Vec::<String>::new());
    }
}

/// A block that work not yet committed may have written to, one still open and one of no
/// group are left alone. So is one of which the request would keep something it does not hold.
#[test]
fn a_block_that_may_still_be_used_is_not_touched() {
    let (mut c, probe, written) = cluster("rewrite_refused");
    let mut store = c.client(sim_client_config());
    store.begin_work(1);
    let open = store.write(b"open").unwrap();
    store.begin_work(NO_GROUP);
    let of_none = store.write(b"of no group").unwrap();
    let refused = |block: u64, version: (u64, u32)| {
        send_rewrite(&probe, block, version, &[]);
        let end = rewrite_end(&probe, Duration::from_secs(1));
        assert_eq!(end, Some(RewriteEnd::Refused), "block {block}");
    };
    assert_eq!(locate(&probe, block_of(open)).1, BlockState::Open);
    refused(block_of(open), (0, 0));
    // An id the lookup service never gave out.
    refused(1 << 40, (0, 0));
    // Sealed, and the line has not passed it.
    wait_until_sealed(&c, &probe, block_of(open));
    refused(block_of(open), version(&probe, block_of(open)));
    // Sealed for long, and of no group.
    wait_until_sealed(&c, &probe, block_of(of_none));
    c.network.run_for(Duration::from_secs(2));
    refused(block_of(of_none), version(&probe, block_of(of_none)));
    assert_reads(
        &mut c,
        &vec![(open, b"open".to_vec()), (of_none, b"of no group".to_vec())],
    );

    let block = block_of(written[0].0);
    let before = version(&probe, block);
    let mut keep = runs_of(&written);
    keep.push(Run {
        client_id: u32::MAX,
        first_seq: 4,
        count: 2,
    });
    let id = (u64::from(u32::MAX) << 32) | 4;
    assert_eq!(rewrite(&probe, block, &keep), RewriteEnd::Missing { id });
    assert_eq!(version(&probe, block), before);
    assert_holds_only(&c, &probe, &written, &Vec::new());
}

/// The servers that did not write the new file still have the old one until they have
/// copied it. If the new file is lost before that, the old one is the block's version again.
#[test]
fn a_new_file_lost_before_it_was_copied_leaves_the_old_one() {
    let (mut c, probe, written) = cluster("rewrite_lost");
    let block = block_of(written[0].0);
    let old = version(&probe, block);
    let old_file = sealed_file(&c, 0, block).unwrap();
    let (kept, gone) = halves(&written);
    send_rewrite(&probe, block, old, &runs_of(&kept));
    // The moment the new version is on record, one server has it.
    while version(&probe, block) == old {
        c.network.run_for(Duration::from_millis(1));
    }
    let has_old = |c: &SimCluster, i: usize| sealed_file(c, i, block).as_ref() == Some(&old_file);
    let writer: Vec<usize> = (0..3).filter(|&i| !has_old(&c, i)).collect();
    assert_eq!(writer.len(), 1, "the others have not copied it yet");
    c.stop_server(writer[0]);

    c.network.run_for(Duration::from_secs(3));
    assert_eq!(version(&probe, block), old);
    assert_reads(&mut c, &written);

    // The writer comes back with the new file, and copies the old one.
    c.start_server(writer[0]);
    c.network.run_for(Duration::from_secs(2));
    assert_eq!(version(&probe, block), old);
    assert_holds_only(&c, &probe, &written, &Vec::new());
    // The next pass does it again.
    rewrite(&probe, block, &runs_of(&kept));
    assert_holds_only(&c, &probe, &kept, &gone);
}

/// A server that is away during a rewrite, or while a block is deleted, catches up when it
/// is back.
#[test]
fn a_server_that_was_away_catches_up() {
    let (mut c, probe, written) = cluster("rewrite_away");
    let block = block_of(written[0].0);
    let (kept, gone) = halves(&written);
    // It stops after the rewrite began and before the new file could reach it.
    let old = version(&probe, block);
    send_rewrite(&probe, block, old, &runs_of(&kept));
    while version(&probe, block) == old {
        c.network.run_for(Duration::from_millis(1));
    }
    let (new_length, _) = version(&probe, block);
    let length = |c: &SimCluster, i: usize| sealed_file(c, i, block).unwrap().len() as u64;
    let away = (0..3).find(|&i| length(&c, i) != new_length).unwrap();
    c.stop_server(away);
    c.network.run_for(Duration::from_secs(3));
    assert_eq!(length(&c, away), old.0);
    assert_reads(&mut c, &kept);

    // While a server is lost, no further rewrite starts, since fewer servers would be left
    // to fall back on. A deletion needs none.
    let (fewer, _) = halves(&kept);
    assert_eq!(
        rewrite(&probe, block, &runs_of(&fewer)),
        RewriteEnd::Refused
    );
    c.start_server(away);
    c.network.run_for(Duration::from_secs(1));
    assert_holds_only(&c, &probe, &kept, &gone);

    c.stop_server(away);
    c.network.run_for(Duration::from_secs(2));
    assert_eq!(rewrite(&probe, block, &[]), RewriteEnd::Freed);
    c.network.run_for(Duration::from_secs(1));
    assert_eq!(files_of(&c, block).len(), 1, "on the server that is away");
    // The lookup service has started again too, so only the journal knows.
    c.stop_lookup();
    c.start_lookup();
    c.start_server(away);
    c.network.run_for(Duration::from_secs(1));
    assert_eq!(files_of(&c, block), Vec::<String>::new());
}

/// A block is deleted while a server outside its set is copying it in place of a lost one.
/// The copy goes too.
#[test]
fn a_copy_under_way_is_dropped_with_its_block() {
    let (c, probe, written) = cluster_of("free_copying", 4);
    let block = block_of(written[0].0);
    let set = locate(&probe, block).0;
    let spare = (0..4).find(|&i| !set.contains(&c.servers[i])).unwrap();
    c.stop_server(index_of(&c, set[0]));
    let old = version(&probe, block);
    let copying = |c: &SimCluster| {
        let prefix = format!("{spare}/");
        files_of(c, block).iter().any(|f| f.starts_with(&prefix))
    };
    while !copying(&c) {
        c.network.run_for(Duration::from_millis(1));
    }
    assert_eq!(
        locate(&probe, block).0,
        set,
        "it has not taken the place yet"
    );
    send_rewrite(&probe, block, old, &[]);
    let end = rewrite_end(&probe, Duration::from_secs(1));
    assert_eq!(end, Some(RewriteEnd::Freed));
    c.start_server(index_of(&c, set[0]));
    c.network.run_for(Duration::from_secs(2));
    assert_eq!(files_of(&c, block), Vec::<String>::new());
}

/// The lookup service loses power with the record of a new version, or of a deletion, not
/// yet durable. No server may have acted on such a deletion.
#[test]
fn a_power_loss_of_the_lookup_service_undoes_what_was_not_recorded() {
    for (mut c, probe, written) in [cluster("rewrite_power"), single("rewrite_power_single")] {
        let block = block_of(written[0].0);
        let (kept, _) = halves(&written);
        let old = version(&probe, block);
        let stops_at_the_answer = |m: &Message| matches!(m, Message::RewriteEnded { .. });
        (c.network).crash_on(NodeId::LOOKUP, Crash::PowerLoss, stops_at_the_answer);
        send_rewrite(&probe, block, old, &runs_of(&kept));
        c.network.run_for(Duration::from_secs(4));
        assert_eq!(c.network.planned_crashes(), 0);
        assert_eq!(c.network.stats().power_losses, 1);
        // With one copy, the new file is all there is. With three, the old one is copied back.
        wait_until_sealed(&c, &probe, block);
        assert_eq!(version(&probe, block) == old, c.servers.len() == 3);
        assert_reads(&mut c, &kept);

        let held = files_of(&c, block);
        assert_eq!(held.len(), c.servers.len());
        let now = version(&probe, block);
        let stops_at_the_request = |m: &Message| matches!(m, Message::Rewrite { .. });
        (c.network).crash_on(NodeId::LOOKUP, Crash::PowerLoss, stops_at_the_request);
        send_rewrite(&probe, block, now, &[]);
        c.network.run_for(Duration::from_secs(2));
        assert_eq!(c.network.planned_crashes(), 0);
        assert_eq!(c.network.stats().power_losses, 2);
        assert_eq!(files_of(&c, block), held);
        assert_eq!(version(&probe, block), now);
        assert_reads(&mut c, &kept);
    }
}

/// A server stops while its disk worker writes the new file. It starts again with the old
/// one, without the unfinished one, and the rewrite goes on.
#[test]
fn a_server_that_stops_while_it_writes_starts_again_with_the_old_file() {
    for (c, probe, written) in [cluster("rewrite_stops"), single("rewrite_stops_single")] {
        let block = block_of(written[0].0);
        let (kept, gone) = halves(&written);
        let old = version(&probe, block);
        send_rewrite(&probe, block, old, &runs_of(&kept));
        let writing = |c: &SimCluster| {
            let build = files_of(c, block)
                .into_iter()
                .find(|f| f.ends_with(".build"));
            build.map(|f| f[..1].parse::<usize>().unwrap())
        };
        let writer = loop {
            match writing(&c) {
                Some(i) => break i,
                None => c.network.run_for(Duration::from_micros(200)),
            }
        };
        c.stop_server(writer);
        assert_eq!(version(&probe, block), old);
        assert!(writing(&c).is_some());
        c.start_server(writer);
        assert_eq!(writing(&c), None, "deleted at the start");
        assert!(sealed_file(&c, writer, block).is_some());
        assert!(!open_file_exists(&c, writer, block));
        let end = rewrite_end(&probe, Duration::from_secs(5));
        assert!(matches!(end, Some(RewriteEnd::Sealed { .. })), "{end:?}");
        assert_holds_only(&c, &probe, &kept, &gone);
    }
}

/// Clients read a block's kept allocations over and over while it is rewritten several
/// times. A read may reach a server while it swaps the files, and then asks again.
#[test]
fn reads_go_on_while_a_block_is_rewritten() {
    for (mut c, probe, written) in [cluster("rewrite_reads"), single("rewrite_reads_single")] {
        let block = block_of(written[0].0);
        let store = c.client(ClientConfig {
            cache_budget: 0,
            ..sim_client_config()
        });
        let kept: Written = written[..2].to_vec();
        for left in (2..written.len()).rev() {
            let old = version(&probe, block);
            send_rewrite(&probe, block, old, &runs_of(&written[..left].to_vec()));
            while rewrite_end(&probe, Duration::from_micros(1)).is_none() {
                for (key, bytes) in &kept {
                    assert_eq!(store.read(*key).as_ref(), Ok(bytes), "{key}");
                }
            }
            assert_ne!(version(&probe, block), old);
            wait_until_sealed(&c, &probe, block);
        }
        assert_holds_only(&c, &probe, &kept, &written[2..].to_vec());
    }
}

/// A block's group must have a line before anything of it is given back, so with no line
/// nothing is.
#[test]
fn with_no_lines_nothing_is_given_back() {
    let mut c = cluster_with("rewrite_no_lines", tiny_server_config());
    let mut store = c.client(sim_client_config());
    store.begin_work(1);
    let written = write_some(&mut store, 30, 60, 1);
    let probe = c.endpoint();
    let block = block_of(written[0].0);
    wait_until_sealed(&c, &probe, block);
    c.network.run_for(Duration::from_secs(5));
    assert_eq!(rewrite(&probe, block, &[]), RewriteEnd::Refused);
    assert_reads(&mut c, &written);
}
