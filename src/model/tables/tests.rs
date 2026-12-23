//! Tests of the table model, on a simulated cluster with the caps of the client API's
//! tests, and with chunks of rows cut at 64 bytes (`store::DEFAULT_CHUNK_MAX`), so that a
//! table of a few rows spans several chunks and leaves.

mod alter;
mod alter_merge;
mod batch;
mod catalog;
mod catch_up;
mod chosen;
mod chunk_merge;
mod chunks;
mod codec;
mod faults;
mod fullness;
mod index_names;
mod indexes;
mod keys;
mod leases;
mod merge;
mod replay;
mod rows;
mod rows_merge;
mod schema;
mod stats;
mod stop;
mod store;
mod stored;
mod support;
