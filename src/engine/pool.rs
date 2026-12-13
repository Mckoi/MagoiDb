//! Client sets and the pool that hands them out.

use std::ops::{Deref, DerefMut};

use super::{Connector, Engine, Error, Settings};
use crate::block_store::ClusterBlockStore;
use crate::partition::{Head, PartitionClient, PendingCommit};
use crate::transport::Endpoint;
use crate::wire::NodeId;

/// A partition client and a block client, each on an endpoint of its own. A
/// transaction or view takes a whole set, so that nothing is shared while it blocks.
pub(super) struct ClientSet<E: Endpoint> {
    pub(super) partitions: PartitionClient<E>,
    pub(super) partitions_at: NodeId,
    /// The block client. A transaction or view moves it into its tree, and puts it
    /// back when it ends.
    pub(super) store: Option<ClusterBlockStore<E>>,
    pub(super) store_at: NodeId,
    /// The state of the generator for `Partition::pause_up_to`'s waits, seeded with the partition
    /// client's first address.
    rng: u64,
}

impl<E: Endpoint> ClientSet<E> {
    pub(super) fn new<C: Connector<Endpoint = E>>(connector: &C, settings: &Settings) -> Self {
        let partitions = connector.endpoint();
        let partitions_at = partitions.id();
        let store = connector.endpoint();
        let store_at = store.id();
        Self {
            partitions: PartitionClient::new(
                partitions,
                connector.lookup(),
                settings.partition_client.clone(),
            ),
            partitions_at,
            store: Some(ClusterBlockStore::new(
                store,
                connector.lookup(),
                settings.block_client.clone(),
            )),
            store_at,
            rng: partitions_at.0,
        }
    }

    /// Drops both clients and closes their addresses.
    pub(super) fn release<C: Connector<Endpoint = E>>(self, connector: &C) {
        let (partitions_at, store_at) = (self.partitions_at, self.store_at);
        drop(self);
        connector.release(partitions_at);
        connector.release(store_at);
    }

    /// Replaces the partition client with a new one on a new endpoint, after a commit
    /// that ended in doubt, so that its client id sends nothing more and no late reply
    /// to the commit reaches a later request. The block client stays.
    fn renew_partition_client<C: Connector<Endpoint = E>>(
        &mut self,
        connector: &C,
        settings: &Settings,
    ) {
        let endpoint = connector.endpoint();
        let at = endpoint.id();
        let client = PartitionClient::new(
            endpoint,
            connector.lookup(),
            settings.partition_client.clone(),
        );
        drop(std::mem::replace(&mut self.partitions, client));
        connector.release(std::mem::replace(&mut self.partitions_at, at));
    }

    /// The next number of splitmix64.
    fn random(&mut self) -> u64 {
        self.rng = self.rng.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.rng;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }
}

/// A client set taken from the pool. It goes back when the lease is dropped, so every
/// way out of a call, an error or a panic included, returns it.
pub(super) struct Lease<C: Connector> {
    engine: Engine<C>,
    set: Option<ClientSet<C::Endpoint>>,
}

impl<C: Connector> Lease<C> {
    pub(super) fn new(engine: Engine<C>, set: ClientSet<C::Endpoint>) -> Self {
        Self {
            engine,
            set: Some(set),
        }
    }

    /// Replaces the partition client after a commit that ended in doubt.
    pub(super) fn renew_partition_client(&mut self) {
        let inner = &self.engine.inner;
        let set = self
            .set
            .as_mut()
            .expect("a lease holds its set until it ends");
        set.renew_partition_client(&inner.connector, &inner.settings);
    }

    /// Resumes a commit that ended in doubt, and renews the partition client if it is
    /// still in doubt.
    pub(super) fn resume(&mut self, pending: PendingCommit) -> Result<Head, Error> {
        let result = self.partitions.resume(pending).map_err(Error::from);
        if matches!(result, Err(Error::InDoubt(_))) {
            self.renew_partition_client();
        }
        result
    }

    pub(super) fn random(&mut self) -> u64 {
        self.set
            .as_mut()
            .expect("a lease holds its set until it ends")
            .random()
    }
}

impl<C: Connector> Deref for Lease<C> {
    type Target = ClientSet<C::Endpoint>;

    fn deref(&self) -> &Self::Target {
        self.set
            .as_ref()
            .expect("a lease holds its set until it ends")
    }
}

impl<C: Connector> DerefMut for Lease<C> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.set
            .as_mut()
            .expect("a lease holds its set until it ends")
    }
}

impl<C: Connector> Drop for Lease<C> {
    fn drop(&mut self) {
        if let Some(set) = self.set.take() {
            self.engine.give_back(set);
        }
    }
}
