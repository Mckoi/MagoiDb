//! End-to-end tests of the block services on a simulated network: the seal protocol,
//! driven message by message where it matters, and the neighbour count.

mod by_hand;
mod crashes;
mod damage;
mod model;
mod neighbours;
mod repair;
mod rewrite;
mod seal;
mod single;
mod support;
