//! What a partition's log costs, as `docs/commit-log-plan.md`, section 1, measures it:
//! an ignored test that drives one partition server by hand, a single member with no
//! lookup service, no network and no worker, and reports the files, the time to start
//! and to take over, and the memory held. Run in release, in two processes, so that each
//! one's peak is its own:
//!
//! ```text
//! DB_LOG_DIR=dir DB_LOG_COMMITS=1000000 DB_LOG_PER_CLIENT=1000 DB_LOG_PHASE=build \
//!     cargo test --release -p magoidb --lib the_log_s_costs -- --ignored --nocapture
//! DB_LOG_DIR=dir DB_LOG_PHASE=open cargo test ... (the same)
//! ```
//!
//! `build` makes the partition and adds `DB_LOG_COMMITS` commits, `DB_LOG_PER_CLIENT` to
//! a client, a millisecond for every ten; `open` starts the server on what it left, as a
//! replica, then takes over as primary. Memory is the process's resident set, so only
//! on Linux.

use std::path::PathBuf;
use std::time::Instant;

use crate::partition::WorkerHost;
use crate::partition::{PartitionServer, PartitionServerConfig};
use crate::service::{Envelope, Outbox, Service};
use crate::transport::LocalEndpoint;
use crate::wire::{Message, NodeId, Outcome, PartitionMeta, Time, TreeCaps};

const ME: NodeId = NodeId(500);
const WORKER: NodeId = NodeId(1 << 32);
const PARTITION: u64 = 1;

/// Starts no thread: the test answers the worker's jobs itself.
#[derive(Clone)]
struct NoWorker;

impl WorkerHost for NoWorker {
    type Endpoint = LocalEndpoint;

    fn start(&self, _body: Box<dyn FnOnce(LocalEndpoint, LocalEndpoint) + Send>) -> NodeId {
        WORKER
    }

    fn stop(&self, _worker: NodeId) {}
}

fn env(name: &str) -> Option<String> {
    std::env::var(name).ok()
}

/// The process's resident set and its peak, in MB, where the system says.
fn memory() -> (f64, f64) {
    let status = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    let field = |name: &str| {
        status
            .lines()
            .find(|l| l.starts_with(name))
            .and_then(|l| l.split_whitespace().nth(1))
            .and_then(|kb| kb.parse::<f64>().ok())
            .map_or(f64::NAN, |kb| kb / 1024.0)
    };
    (field("VmRSS:"), field("VmHWM:"))
}

fn open(dir: &PathBuf) -> PartitionServer<NoWorker> {
    let config = PartitionServerConfig {
        sync_log: false,
        ..PartitionServerConfig::default()
    };
    PartitionServer::open(
        dir,
        config,
        ME,
        NodeId::LOOKUP,
        NoWorker,
        crate::model::registry(),
    )
    .unwrap()
}

/// Hands `message` to the server, from `from`, and returns what it sends.
fn hand(
    server: &mut PartitionServer<NoWorker>,
    from: NodeId,
    request_id: u64,
    message: Message,
    now: Time,
) -> Vec<crate::service::Outgoing> {
    let mut out = Outbox::new();
    let envelope = Envelope {
        from,
        request_id,
        message,
    };
    server.handle(envelope, now, &mut out);
    out.take()
}

/// Makes the server primary in `epoch`, as the lookup service would.
fn appoint(server: &mut PartitionServer<NoWorker>, epoch: u64, now: Time) {
    let meta = PartitionMeta {
        name: "db".to_string(),
        kind: "head-only".to_string(),
        caps: TreeCaps::DEFAULT,
        group: 1,
        line: 0,
    };
    let promise = Message::Promise {
        partition_id: PARTITION,
        epoch,
        meta: meta.clone(),
    };
    hand(server, NodeId::LOOKUP, 1, promise, now);
    let appoint = Message::Appoint {
        partition_id: PARTITION,
        epoch,
        primary: ME,
        members: vec![ME],
        meta,
    };
    hand(server, NodeId::LOOKUP, 2, appoint, now);
    assert_eq!(server.primary_epoch(PARTITION), Some(epoch));
}

#[test]
#[ignore = "a measurement: run in release with DB_LOG_DIR and DB_LOG_PHASE"]
fn the_log_s_costs() {
    let dir = PathBuf::from(env("DB_LOG_DIR").expect("DB_LOG_DIR"));
    let phase = env("DB_LOG_PHASE").expect("DB_LOG_PHASE");
    let file_mb = || {
        std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| {
                let e = e.unwrap();
                let len = e.metadata().unwrap().len() as f64 / 1e6;
                format!("{} {len:.1} MB", e.file_name().to_string_lossy())
            })
            .collect::<Vec<_>>()
            .join(", ")
    };
    if phase == "build" {
        let commits: u64 = env("DB_LOG_COMMITS").map_or(1_000_000, |v| v.parse().unwrap());
        let per_client: u64 = env("DB_LOG_PER_CLIENT").map_or(1_000, |v| v.parse().unwrap());
        let (before, _) = memory();
        let mut server = open(&dir);
        appoint(&mut server, 1, Time(0));
        let mut head = (1, None);
        let started = Instant::now();
        for i in 0..commits {
            let now = Time(i / 10);
            let commit = Message::Commit {
                partition_id: PARTITION,
                epoch: 1,
                commit_id: ((1 + i / per_client) << 32) | (1 + i % per_client),
                base_index: head.0,
                base_root: head.1,
                root: Some(u128::from(i) + 1),
                group: 1,
                oldest: None,
            };
            let sent = hand(&mut server, NodeId(1000), i, commit, now);
            let job = sent
                .iter()
                .find_map(|o| match o.message {
                    Message::Evaluate { job, .. } => Some(job),
                    _ => None,
                })
                .expect("a job for the worker");
            let verdict = Message::Verdict {
                job,
                outcome: Outcome::Accept,
            };
            let sent = hand(&mut server, WORKER, job, verdict, now);
            head = sent
                .iter()
                .find_map(|o| match o.message {
                    Message::Committed { index, root } => Some((index, root)),
                    _ => None,
                })
                .expect("committed");
            if i % 1024 == 1023 {
                server.tick(now, &mut Outbox::new());
            }
        }
        let took = started.elapsed();
        let (after, peak) = memory();
        println!(
            "built {commits} commits, {per_client} a client, in {took:.1?} ({:.0} a second); \
             held by the primary {:.1} MB, peak {peak:.1} MB; {}",
            commits as f64 / took.as_secs_f64(),
            after - before,
            file_mb()
        );
    } else {
        let (before, _) = memory();
        let started = Instant::now();
        let mut server = open(&dir);
        let opened = started.elapsed();
        let (replica, peak) = memory();
        let started = Instant::now();
        appoint(&mut server, 2, Time(0));
        let took_over = started.elapsed();
        let (primary, _) = memory();
        println!(
            "start {opened:.1?}, held by a replica {:.1} MB, peak {peak:.1} MB; take over \
             {took_over:.1?}, held by the primary {:.1} MB; {}",
            replica - before,
            primary - before,
            file_mb()
        );
        drop(server);
    }
}
