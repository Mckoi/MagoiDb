//! End-to-end tests of the partition service on a simulated network: the commit
//! protocol, merging, replication and failover, and the model test with faults.

mod bases;
mod between;
mod by_hand;
mod commits;
mod crashes;
mod local;
mod measure;
mod merges;
mod model;
mod servers;
mod support;
