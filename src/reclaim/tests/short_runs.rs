//! A system that is only ever started for minutes, with the intervals of the defaults. Its blocks
//! are sealed, its unused space is given back and its old versions are dropped all the same,
//! because every interval counts the time that the system was stopped.

use std::time::Duration;

use super::retention::{change, window};
use super::support::{Sweeper, settings};
use super::work::{Db, Versions};
use crate::lookup::LookupConfig;
use crate::reclaim::ReclaimConfig;
use crate::test_support::{
    PLAIN, SimCluster, client_partition, sim_lookup_config, tiny_server_config,
};
use crate::transport::sim::SimConfig;

const DAY: Duration = Duration::from_secs(24 * 3600);
const RUN: Duration = Duration::from_secs(2 * 60);

/// Bytes that are uploaded and never stored, so no version uses them.
fn upload_nothing(db: &Db) {
    let mut upload = db.upload();
    upload.append(&[9; 600]).unwrap();
    upload.finish().unwrap();
}

/// Two minutes a day for ten days, with changes on the first five. One partition keeps its
/// versions for three days, and the other for ever.
#[test]
fn a_system_that_runs_for_minutes_a_day_is_cleaned_up() {
    let defaults = LookupConfig::default();
    let lookup = LookupConfig {
        max_open_age: defaults.max_open_age,
        unfinished_for: Some(ReclaimConfig::default().unfinished_for),
        ..sim_lookup_config()
    };
    assert_eq!(lookup.line_every, defaults.line_every);
    let sim = SimConfig::default();
    let mut c = SimCluster::new("short_runs", sim, 3, tiny_server_config(), lookup);
    c.add_partition_servers(3);
    let mut versions = Versions::default();
    for day in 0..10 {
        if day > 0 {
            c.start_lookup();
            for i in 0..3 {
                c.start_server(i);
                c.start_partition_server(i);
            }
            c.network.run_for(Duration::from_secs(2));
        }
        let started = c.network.now();
        let engine = c.engine(settings());
        let dbs = ["short", "all"].map(|name| client_partition(&engine, name, PLAIN));
        if day == 0 {
            dbs[0].set_retention(window(3 * 24 * 3600, 1)).unwrap();
        }
        // All that is unused goes, however little of a block it is.
        let config = ReclaimConfig {
            rewrite_at: 1,
            ..ReclaimConfig::default()
        };
        let sweeper = Sweeper::start_with(&mut c, config);
        if day < 5 {
            for n in 0..4 {
                for db in &dbs {
                    change(db, day * 4 + n);
                }
            }
            upload_nothing(&dbs[0]);
        }
        versions.note(&c, &dbs);
        c.network.run_for(RUN - c.network.now().since(started));
        versions.check(&c);
        let space = sweeper.space(false);
        if day == 9 {
            // Nothing was written for five days, so every block is sealed and below the line.
            let group = &space.groups[0];
            assert_eq!((group.unfinished, group.dead), (0, 0), "{space}");
            assert!(group.given_back > 5 * 600, "{space}");
            assert_eq!((&group.stopped, &group.held_by), (&None, &None));
            let from = dbs.each_ref().map(|db| db.kept().unwrap().from);
            let last = versions.read.keys().filter(|(name, _)| name == "short");
            let last = last.map(|&(_, index)| index).max().unwrap();
            assert!(from[0] > last / 2 && from[1] <= 1, "{from:?} of {last}");
        }
        sweeper.stop(&c);
        c.stop_all();
        c.network.run_for(DAY - RUN);
    }
}
