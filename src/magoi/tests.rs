//! Tests of the client API: on a simulated cluster with the client on the test's
//! thread, and in `local`, on `LocalNetwork` threads.

mod appends;
mod basics;
mod edits;
mod handles;
mod local;
mod support;
mod transact;
mod views;
