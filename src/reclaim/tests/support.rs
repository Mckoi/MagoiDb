//! Shared helpers: a simulated cluster with a sweeper, and what a full walk of every
//! version finds.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use crate::block_store::BlockKey;
use crate::btree::{BTree, BTreeConfig, Snapshot};
use crate::engine::{Settings, Uploaded};
use crate::lookup::LookupConfig;
use crate::reclaim::collector::{self, CollectorSetup};
use crate::reclaim::marker::{self, MarkerSetup};
use crate::reclaim::{ReclaimConfig, Space};
use crate::test_support::{
    SimCluster, client_settings, sim_client_config, sim_lookup_config, sim_partition_client_config,
    tiny_server_config,
};
use crate::transport::Endpoint;
use crate::transport::sim::{SimConfig, SimEndpoint};
use crate::wire::{Message, NodeId, Sweep, chunk, decode_frame, encode_frame};

/// Everything happens within seconds, and a marker holds eight links in memory.
pub(super) fn quick() -> ReclaimConfig {
    ReclaimConfig {
        enabled: true,
        markers: 2,
        unfinished_for: Duration::from_secs(3),
        sweep_every: Duration::from_secs(1),
        check_every: Duration::from_secs(2),
        look_every: Duration::from_millis(500),
        memory: 8 * 32,
    }
}

/// Three servers of each kind and two groups, with lines that move as [`quick`] says.
pub(super) fn cluster(name: &str, sim: SimConfig) -> SimCluster {
    let lookup = LookupConfig {
        groups: 2,
        max_open_age: Duration::from_secs(1),
        unfinished_for: Some(quick().unfinished_for),
        line_every: quick().sweep_every,
        ..sim_lookup_config()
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
        let config = quick();
        let dir = c.dir().join("reclaim");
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
pub(super) struct Oracle(BTree<crate::block_store::ClusterBlockStore<SimEndpoint>>);

impl Oracle {
    pub(super) fn new(c: &mut SimCluster) -> Self {
        let store = c.client(sim_client_config());
        Self(BTree::open(store, None, BTreeConfig::default()).unwrap())
    }

    /// Every block the version at `root` uses.
    pub(super) fn reach(&self, root: Option<BlockKey>) -> Blocks {
        let mut blocks = Blocks::new();
        let note = |block: BlockKey, len: u64| {
            blocks.insert(block.as_u128(), len + chunk::PER_ALLOCATION);
        };
        (self.0)
            .links_at(Snapshot::at(None), Snapshot::at(root), note)
            .unwrap();
        blocks
    }

    /// Every block that the bytes of an upload take.
    pub(super) fn reach_of(&self, uploaded: &Uploaded) -> Blocks {
        self.reach(uploaded.at().root())
    }

    /// The blocks used by some version of the partition, and those used by its newest.
    pub(super) fn versions(&self, c: &mut SimCluster, name: &str) -> (Blocks, Blocks) {
        let mut client = c.partition_client();
        let head = client.head(name).unwrap();
        let roots: BTreeSet<Option<u128>> = (1..=head.index)
            .map(|i| client.entry(name, i).unwrap().root.map(BlockKey::as_u128))
            .collect();
        let mut all = Blocks::new();
        for root in roots {
            all.extend(self.reach(root.map(BlockKey::from_u128)));
        }
        (all, self.reach(head.root))
    }
}
