//! Tests of the SQL layer (`docs/sql-layer-plan.md`, section 11, and
//! `docs/sql-expressions-plan.md`, section 15), on the simulated cluster. What a script
//! file of `sqltests/` can hold is written there, not here.

mod aggregates;
mod atomic;
mod cast;
mod compare;
mod concurrent;
mod create_table;
mod cut;
mod delete;
mod depth;
mod distinct;
mod functions;
mod group;
mod group_oracle;
mod halloween;
mod held;
mod indexes;
mod insert;
mod join_budget;
mod join_names;
mod join_oracle;
mod join_order;
mod join_picking;
mod joins;
mod like;
mod limit;
mod model;
mod names;
mod oracle;
mod order;
mod order_oracle;
mod outer;
mod params;
mod picking;
mod pipeline;
mod ranges;
mod reads;
mod select;
mod support;
mod system;
mod types;
mod update;
mod write_model;
mod write_oracle;
