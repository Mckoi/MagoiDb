//! Tests of the runner (`docs/sql-test-suite-plan.md`, section 12). Most are scripts
//! given as strings, many of which must fail, each asserting the failure it reports.

mod bless;
mod carets;
mod format;
mod isolation;
mod must_fail;
mod must_pass;
mod named;
mod support;
mod value;
