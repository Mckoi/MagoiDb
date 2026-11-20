//! Tests of the collections, on a simulated cluster with the caps of the client API's
//! tests: leaves of 16 bytes and branches of 4 entries, so that every collection of
//! more than a few elements spans several leaves and levels.

mod codec;
mod delimited;
mod fixed;
mod merge;
mod queue;
mod shapes;
mod sorted;
mod strings;
mod support;
mod together;
