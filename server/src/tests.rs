//! The server and its client on real sockets, over a system of the single shape that does not
//! sync its files (`docs/sql-server-plan.md`, section 11).

mod batches;
mod commits;
mod endings;
mod large;
mod profiles;
mod retention;
mod soak;
mod stopping;
mod support;
mod tls;
mod transactions;
mod welcome;
