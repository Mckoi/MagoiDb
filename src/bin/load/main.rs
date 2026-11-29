//! A load tool for the block and partition services (`docs/service-throughput-plan.md`,
//! section 3). It runs a real cluster on `LocalNetwork` threads, in directories on
//! disk, with syncing on, and reports what clients saw and what each service's runner
//! counted.
//!
//! ```text
//! cargo run --release -- [scenario] [options]
//!
//! scenarios:
//!   all              writes, reads, seals and commits, one after another (the default)
//!   writes           N clients writing allocations of S bytes
//!   reads            reads of a data set just written, alone and during writes
//!   seals            writes while full blocks are sealed
//!   commits          commits to one partition and to several
//!   flushes          a B-tree flushed with writes in flight together, and one at a time
//!   tables           the table model's calls at 10k, 100k and 1M rows (not in `all`)
//!   tables-writers   several writers on one table, merged (not in `all`)
//!   catch-up-reads   the reads of an index's catch-up, at 1M rows (not in `all`)
//!   index-build      an index built alone and beside a writer (not in `all`)
//!   sql-costs        the SQL planner's reads in rows walked, at 100k and 1M rows
//!                    (not in `all`)
//!   write-data DIR   writes a data set into DIR, keeps it and exits
//!   read-data DIR    starts the cluster from DIR and reads the data set back
//!   settle DIR       starts the cluster from DIR, has every open block sealed, and
//!                    stops once each is, so that later runs read only sealed blocks
//!   sync-probe DIR   appends to a file in DIR while another thread syncs it, through
//!                    each kind of handle (not in `all`)
//!
//! options:
//!   --clients N[,N...]  client counts to run (writes, reads, tables-writers; first one
//!                       for seals; for commits, each count on one partition and on a
//!                       partition each, instead of 1/1, 4/1 and 4/4)
//!   --size BYTES        allocation size (default 4096; 65536 for seals; for
//!                       sync-probe, the bytes of each entry appended)
//!   --batch N           allocations each client writes together (writes, seals)
//!   --seconds S         how long each measurement runs
//!   --mib M             most MiB a data set holds (and a flushed tree, default 16)
//!   --rows N[,N...]     table sizes to run (tables, index-build; default
//!                       10000,100000,1000000; sql-costs, default 100000,1000000;
//!                       the first for tables-writers, default 100000, and for
//!                       catch-up-reads, default 1000000)
//!   --ops N             calls each tables run times (default 400; a quarter as whole
//!                       transactions); entries catch-up-reads commits (default 10000);
//!                       calls of each sql-costs line a round (default 4000)
//!   --rate N            appends a second (sync-probe, default 1000)
//!   --dir DIR           where temporary clusters go (default: the system temp dir)
//!   --scrub-rate BYTES  bytes a second each block server scrubs (default 16 MiB)
//!   --read-workers N    read workers on each block server (default 4; 0 reads on its
//!                       own thread)
//!   --no-sync           turns syncing off in every service
//!   --sync-thread       runs each service's syncs on a sync thread of its own
//!                       (off by default, as in the library)
//!   --open-pool N       open blocks the lookup service hands out in turn (default 2)
//!   --servers N         N block servers with N copies of each block, and N partition
//!                       servers with N members for each partition (default 3; at 1,
//!                       `LocalConfig::single()` for the scenarios on `Magoi::local`)
//! ```

mod build;
mod catch_up;
mod clients;
mod cluster;
mod options;
mod probe;
mod report;
mod scenarios;
mod sql_costs;
mod tables;
mod writers;

use crate::options::Options;

type Result<T> = std::result::Result<T, String>;

fn main() {
    let options = match Options::parse(std::env::args().skip(1)) {
        Ok(options) => options,
        Err(why) => {
            eprintln!("{why}\n\n{}", usage());
            std::process::exit(2);
        }
    };
    if let Err(why) = options.run() {
        eprintln!("error: {why}");
        std::process::exit(1);
    }
}

fn usage() -> &'static str {
    "usage: load [all|writes|reads|seals|commits|flushes|tables|tables-writers|catch-up-reads|index-build|sql-costs|write-data DIR|read-data DIR|settle DIR|sync-probe DIR] \
     [--clients N[,N...]] [--size BYTES] [--batch N] [--seconds S] [--mib M] [--dir DIR] \
     [--scrub-rate BYTES] [--read-workers N] [--rows N[,N...]] [--ops N] [--rate N] [--no-sync] [--sync-thread] [--servers N] [--open-pool N]"
}
