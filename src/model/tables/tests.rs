//! Tests of the table model, on a simulated cluster with the caps of the client API's
//! tests, so that a rows record of more than a few rows spans several leaves and
//! levels.

mod alter;
mod alter_merge;
mod batch;
mod catalog;
mod catch_up;
mod chosen;
mod codec;
mod faults;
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
