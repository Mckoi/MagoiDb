//! Shared helpers: a simulated cluster with a sweeper, and what a full walk of every
//! version finds.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::time::Duration;

use crate::block_store::BlockKey;
use crate::btree::{BTree, BTreeConfig, Snapshot};
use crate::engine::{Settings, Uploaded};
use crate::lookup::LookupConfig;
use crate::reclaim::collector::{self, CollectorSetup};
use crate::reclaim::links::{Link, LinkFile};
use crate::reclaim::marker::{self, MarkerSetup};
use crate::reclaim::{PartitionRetention, ReclaimConfig, RetentionChange, Space};
use crate::test_support::{
    SimCluster, client_settings, sim_client_config, sim_lookup_config, sim_partition_client_config,
    tiny_server_config, with_quick_lines,
};
use crate::transport::Endpoint;
use crate::transport::sim::{SimConfig, SimEndpoint};
use crate::wire::{Message, NodeId, Retention, Sweep, chunk, decode_frame, encode_frame};

/// Everything happens within seconds, and a marker holds eight links in memory.
pub(super) fn quick() -> ReclaimConfig {
    ReclaimConfig {
        enabled: true,
        markers: 2,
        unfinished_for: Duration::from_secs(3),
        sweep_every: Duration::from_secs(1),
        expire_every: Duration::from_secs(2),
        check_every: Duration::from_secs(2),
        look_every: Duration::from_millis(500),
        memory: 8 * 32,
        clear: false,
        rewrite_at: 25,
        rewrite_rate: 1 << 30,
        retention: Retention::default(),
    }
}

/// Three servers of each kind and two groups, with lines that move within seconds.
pub(super) fn cluster(name: &str, sim: SimConfig) -> SimCluster {
    cluster_with(name, sim, quick().unfinished_for)
}

/// The same, with blocks protected for `unfinished_for`.
pub(super) fn cluster_with(name: &str, sim: SimConfig, unfinished_for: Duration) -> SimCluster {
    let lookup = LookupConfig {
        groups: 2,
        unfinished_for: Some(unfinished_for),
        // A test may have work outlive the versions it began on, which no real system allows.
        shortest_window: unfinished_for.min(quick().unfinished_for),
        closest_snapshots: Duration::from_secs(1),
        ..with_quick_lines(sim_lookup_config())
    };
    let mut c = SimCluster::new(name, sim, 3, tiny_server_config(), lookup);
    c.add_partition_servers(3);
    c
}

pub(super) fn settings() -> Settings {
    client_settings()
}

/// A sweeper on a simulated cluster. Its threads run until it is stopped.
pub(super) struct Sweeper {
    collector: NodeId,
    markers: Vec<NodeId>,
    asks: SimEndpoint,
}

impl Sweeper {
    pub(super) fn start(c: &mut SimCluster) -> Self {
        Self::start_with(c, quick())
    }

    pub(super) fn start_with(c: &mut SimCluster, config: ReclaimConfig) -> Self {
        Self::start_in(c, config, "reclaim")
    }

    /// A sweeper whose files are in the directory `name` of the system's.
    pub(super) fn start_in(c: &mut SimCluster, config: ReclaimConfig, name: &str) -> Self {
        let dir = c.dir().join(name);
        let mut markers = Vec::new();
        for _ in 0..config.markers {
            let partitions = c.endpoint();
            let setup = MarkerSetup {
                lookup: NodeId::LOOKUP,
                dir: dir.clone(),
                memory: config.memory,
                blocks: sim_client_config(),
                partitions: sim_partition_client_config(),
            };
            let body = move |jobs, blocks| marker::run(jobs, blocks, partitions, setup);
            markers.push(c.network.start_thread(body));
        }
        let setup = CollectorSetup {
            lookup: NodeId::LOOKUP,
            markers: markers.clone(),
            dir,
            config,
        };
        let collector = (c.network).start_thread(move |a, _| collector::run(a, setup));
        Self {
            collector,
            markers,
            asks: c.endpoint(),
        }
    }

    fn ask(&self, sweep: Sweep) -> Result<Sweep, String> {
        let message = Message::Sweep(Box::new(sweep));
        let request = self.asks.now().0;
        let frame = encode_frame(request, self.asks.id(), &message);
        self.asks.send(self.collector, frame);
        let (_, frame) = (self.asks.recv(Duration::from_secs(600))).expect("an answer");
        match decode_frame(&frame).unwrap().message {
            Message::Sweep(sweep) => match *sweep {
                Sweep::Failed(why) => Err(why),
                sweep => Ok(sweep),
            },
            other => panic!("{other:?}"),
        }
    }

    /// Has a stopped group started again, and returns the report made after that.
    pub(super) fn restart(&self, group: u32) -> Result<Space, String> {
        match self.ask(Sweep::Restart { group })? {
            Sweep::Space(space) => Ok(space),
            other => panic!("{other:?}"),
        }
    }

    /// What the partition `name`, or every one, would keep with `change` made.
    pub(super) fn try_retention(
        &self,
        name: Option<&str>,
        change: RetentionChange,
    ) -> Result<Vec<PartitionRetention>, String> {
        let name = name.map(str::to_string);
        match self.ask(Sweep::TryRetention { name, change })? {
            Sweep::Retentions(retentions) => Ok(retentions),
            other => panic!("{other:?}"),
        }
    }

    /// Asks the partition's marker which allocations from `from` up to `to` are in use.
    pub(super) fn used(&self, partition_id: u64, from: u128, to: u128) -> Vec<u128> {
        let ask = Sweep::GetUsed {
            partition_id,
            from,
            to,
        };
        match self.ask_marker(partition_id, ask) {
            Sweep::Used { used, .. } => used.into_iter().map(|(id, _)| id).collect(),
            other => panic!("{other:?}"),
        }
    }

    /// The answer of the partition's marker to `ask`, whatever the collector is doing.
    pub(super) fn ask_marker(&self, partition_id: u64, ask: Sweep) -> Sweep {
        let marker = self.markers[(partition_id % self.markers.len() as u64) as usize];
        let request = self.asks.now().0 + 1;
        let message = Message::Sweep(Box::new(ask));
        (self.asks).send(marker, encode_frame(request, self.asks.id(), &message));
        // Time moves on, so that the next request has a higher number.
        let received = self.asks.recv(Duration::from_secs(10)).expect("an answer");
        match decode_frame(&received.1).unwrap().message {
            Message::Sweep(sweep) => *sweep,
            other => panic!("{other:?}"),
        }
    }

    /// Has everything the sweeper sends to the lookup service and hears from it take `by`
    /// longer.
    pub(super) fn slow_down(&self, c: &SimCluster, by: Duration) {
        for (from, to) in [
            (self.collector, NodeId::LOOKUP),
            (NodeId::LOOKUP, self.collector),
        ] {
            c.network.set_link_delay(from, to, by);
        }
    }

    /// Stops the threads, as an orderly end of the system does.
    pub(super) fn stop(self, c: &SimCluster) {
        c.network.stop_thread(self.collector);
        for marker in self.markers {
            c.network.stop_thread(marker);
        }
    }

    pub(super) fn space(&self, fresh: bool) -> Space {
        let message = Message::Sweep(Box::new(Sweep::GetSpace { fresh }));
        let request = self.asks.now().0;
        for _ in 0..60 {
            let frame = encode_frame(request, self.asks.id(), &message);
            self.asks.send(self.collector, frame);
            let until = self.asks.now().after(Duration::from_secs(10));
            while self.asks.now() < until {
                let received = self.asks.recv(until.since(self.asks.now()));
                let frame = received.and_then(|(_, frame)| decode_frame(&frame).ok());
                if let Some(Message::Sweep(sweep)) = frame.map(|f| f.message)
                    && let Sweep::Space(space) = *sweep
                {
                    return space;
                }
            }
        }
        panic!("the sweeper gives no report");
    }

    /// A report made once every group has been looked at with nothing in its way.
    pub(super) fn settled(&self, c: &SimCluster) -> Space {
        for _ in 0..30 {
            c.network.run_for(Duration::from_secs(2));
            let space = self.space(true);
            let clear = |g: &crate::reclaim::GroupSpace| g.held_by.is_none() && g.unfinished == 0;
            if space.groups.iter().all(clear) {
                return space;
            }
        }
        panic!("the groups never settle: {:?}", self.space(true));
    }
}

/// Blocks by id with the bytes each takes.
pub(super) type Blocks = BTreeMap<u128, u64>;

pub(super) fn total(blocks: &Blocks) -> u64 {
    blocks.values().sum()
}

/// Reads whole versions, with a client that no other part of a test uses.
pub(super) struct Oracle {
    tree: BTree<crate::block_store::ClusterBlockStore<SimEndpoint>>,
    clock: SimEndpoint,
}

impl Oracle {
    pub(super) fn new(c: &mut SimCluster) -> Self {
        let store = c.client(sim_client_config());
        Self {
            tree: BTree::open(store, None, BTreeConfig::default()).unwrap(),
            clock: c.endpoint(),
        }
    }

    /// Every block the version at `root` uses. The walk is made again if servers that
    /// crashed were in its way, for some seconds.
    pub(super) fn reach(&self, root: Option<BlockKey>) -> Blocks {
        let mut failed = None;
        for _ in 0..20 {
            let mut blocks = Blocks::new();
            let note = |block: BlockKey, len: u64| {
                blocks.insert(block.as_u128(), len + chunk::PER_ALLOCATION);
            };
            let walked = (self.tree).links_at(Snapshot::at(None), Snapshot::at(root), note);
            match walked {
                Ok(()) => return blocks,
                Err(err) => failed = Some(err),
            }
            self.clock.recv(Duration::from_millis(500));
        }
        panic!("{failed:?}");
    }

    /// Every block that the bytes of an upload take.
    pub(super) fn reach_of(&self, uploaded: &Uploaded) -> Blocks {
        self.reach(uploaded.at().root())
    }

    /// The blocks used by some version that the partition keeps, and those used by its newest.
    pub(super) fn versions(&self, c: &mut SimCluster, name: &str) -> (Blocks, Blocks) {
        let mut client = c.partition_client();
        let (head, bounds) = client.head_and_bounds(name).unwrap();
        let mut roots: BTreeSet<Option<u128>> = (bounds.cut.max(1)..=head.index)
            .map(|i| client.entry(name, i).unwrap().root.map(BlockKey::as_u128))
            .collect();
        roots.extend(client.snapshots(name).unwrap().1.iter().map(|s| s.root));
        let mut all = Blocks::new();
        for root in roots {
            all.extend(self.reach(root.map(BlockKey::from_u128)));
        }
        (all, self.reach(head.root))
    }
}

/// Every link in the files of a partition in the sweeper's directory `dir`.
pub(super) fn links_of(dir: &Path, partition_id: u64) -> Vec<Link> {
    let listed = std::fs::read_dir(dir.join(format!("partition-{partition_id}"))).unwrap();
    let files = listed.map(|e| LinkFile::open(e.unwrap().path()).unwrap());
    files
        .flat_map(|file| {
            file.scan(0, 16)
                .unwrap()
                .map(Result::unwrap)
                .collect::<Vec<_>>()
        })
        .collect()
}

/// Takes the link `lost` out of the files of a partition in the sweeper's directory `dir`,
/// as a fault in the marker would.
pub(super) fn lose_link(dir: &Path, partition_id: u64, lost: u128) {
    let dir = dir.join(format!("partition-{partition_id}"));
    let mut found = 0;
    for path in std::fs::read_dir(dir).unwrap().map(|e| e.unwrap().path()) {
        let file = LinkFile::open(path.clone()).unwrap();
        let links: Vec<_> = file.scan(0, 16).unwrap().map(Result::unwrap).collect();
        let left: Vec<_> = links.iter().filter(|l| l.0 != lost).collect();
        found += links.len() - left.len();
        LinkFile::write(path, file.first, file.at, left.into_iter().map(|&l| Ok(l))).unwrap();
    }
    assert_eq!(found, 1);
}
