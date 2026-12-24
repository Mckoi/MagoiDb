//! What an operator asks of a running system: what its space is used for, and how long it
//! keeps old versions.

use std::fmt;
use std::io;

use super::{Connector, Engine, Error, Partition};
use crate::partition::Head;
use crate::reclaim::{PartitionRetention, Retention, RetentionChange, Space, ask};
use crate::transport::Endpoint;
use crate::wire::{Bounds, KeptSnapshot, Sweep};

/// Which versions of a partition can be read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Kept {
    /// The oldest version there is. Every version from it on can be read
    /// ([`Partition::view_at`]). It is 0 while none has been dropped.
    pub from: u64,
    /// The versions before that one that are kept as snapshots, the oldest first. They can be
    /// read too.
    pub snapshots: Vec<KeptSnapshot>,
}

/// What a retention does, or would do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RetentionReport {
    pub partitions: Vec<PartitionRetention>,
    /// The retention of partitions made later, if no partition was named.
    pub later: Option<Retention>,
}

impl fmt::Display for RetentionReport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut lines = Vec::new();
        for p in &self.partitions {
            lines.push(format!("partition {}: {}", p.name, p.retention));
            let (left, gone, since) = (p.picked.left, p.picked.gone, p.picked.since);
            lines.push(match p.picked.cut {
                0 if left == 0 => "  nothing has been written to it yet".to_string(),
                0 => format!("  all {left} versions so far are kept"),
                cut => format!("  {left} versions are kept, from {cut} of {since} on"),
            });
            let snapshots = p.picked.snapshots;
            if snapshots.count > 0 {
                let (count, oldest, since) = (snapshots.count, snapshots.oldest, snapshots.since);
                let first = format!("the oldest is {oldest} of {since}");
                lines.push(format!(
                    "  {count} snapshots are kept from before that; {first}"
                ));
            }
            if gone > 0 {
                lines.push(format!("  {gone} other versions go, for good"));
            }
        }
        if let Some(later) = self.later {
            lines.push(format!("partitions made later: {later}"));
        }
        write!(f, "{}", lines.join("\n"))
    }
}

impl<C: Connector> Engine<C> {
    /// What the stored bytes are used for, as the sweeper last found it. Until its first
    /// look, a minute after the start, it knows nothing.
    pub fn space(&self) -> Result<Space, Error> {
        self.ask_space(Sweep::GetSpace { fresh: false })
    }

    /// Has the sweeper look at everything now, and returns what the stored bytes are used
    /// for. It reads every version it has not seen yet, and the branches of the newest one
    /// of each partition that has changed.
    pub fn space_now(&self) -> Result<Space, Error> {
        self.ask_space(Sweep::GetSpace { fresh: true })
    }

    /// Starts a group again that a fault has stopped ([`GroupSpace::stopped`]), and returns
    /// what [`Engine::space_now`] does. What the group uses is found anew from every version
    /// its partitions keep, which can take long, and is checked before any space is given
    /// back. If the check finds a fault, the group is stopped again, and the report says so. A
    /// group that is not stopped is refused.
    ///
    /// [`GroupSpace::stopped`]: super::GroupSpace::stopped
    pub fn restart_group(&self, group: u32) -> Result<Space, Error> {
        self.ask_space(Sweep::Restart { group })
    }

    /// What [`change_retention`](Self::change_retention) would do. Nothing is changed. With an
    /// empty `change` it says what each partition's retention is, and which versions the next
    /// daily pass leaves.
    pub fn try_retention(
        &self,
        partition: Option<&str>,
        change: RetentionChange,
    ) -> Result<RetentionReport, Error> {
        if let Some(name) = partition {
            // The sweeper would report no partition of a name there is none of.
            self.partition(name)?;
        }
        let ask = Sweep::TryRetention {
            name: partition.map(str::to_string),
            change,
        };
        let Sweep::Retentions(partitions) = self.ask_sweeper(ask)? else {
            return Err(Error::Io(io::ErrorKind::InvalidData.into()));
        };
        let later = match partition {
            None => Some(change.of(self.later_retention()?)),
            Some(_) => None,
        };
        let mut lease = self.lease();
        for p in &partitions {
            (lease.partitions).check_retention(Some(&p.name), p.retention)?;
        }
        if let Some(later) = later {
            lease.partitions.check_retention(None, later)?;
        }
        Ok(RetentionReport { partitions, later })
    }

    /// Changes how long old versions are kept: those of `partition`, or, if none is named,
    /// those of every partition there is and of those made later. What `change` leaves out
    /// stays as it is for each.
    ///
    /// Versions that fall out of a shorter window are dropped within minutes, for good. The
    /// report says how many. After that the versions that grow too old are dropped once a day.
    /// A longer window brings none back.
    pub fn change_retention(
        &self,
        partition: Option<&str>,
        change: RetentionChange,
    ) -> Result<RetentionReport, Error> {
        let report = self.try_retention(partition, change)?;
        if change.is_empty() {
            return Ok(report);
        }
        let mut lease = self.lease();
        // First, so that a partition made meanwhile gets it too.
        if let Some(later) = report.later {
            lease.partitions.set_retention(None, later)?;
        }
        for p in &report.partitions {
            (lease.partitions).set_retention(Some(&p.name), p.retention)?;
        }
        Ok(report)
    }

    /// How long partitions made later will keep their old versions.
    pub fn later_retention(&self) -> Result<Retention, Error> {
        Ok(self.lease().partitions.retention(None)?)
    }

    fn ask_space(&self, sweep: Sweep) -> Result<Space, Error> {
        match self.ask_sweeper(sweep)? {
            Sweep::Space(space) => Ok(space),
            _ => Err(Error::Io(io::ErrorKind::InvalidData.into())),
        }
    }

    /// Asks the sweeper, and waits for as long as it takes.
    fn ask_sweeper(&self, sweep: Sweep) -> Result<Sweep, Error> {
        let connector = &self.inner.connector;
        if connector.sweeper().is_none() {
            let why = "the system runs without a sweeper";
            return Err(Error::Io(io::Error::new(io::ErrorKind::Unsupported, why)));
        }
        let endpoint = connector.endpoint();
        let id = endpoint.id();
        let answer = ask(&endpoint, || connector.sweeper(), sweep);
        drop(endpoint);
        connector.release(id);
        answer.map_err(Error::Io)
    }
}

impl<C: Connector> Partition<C> {
    /// How long the partition keeps its old versions.
    pub fn retention(&self) -> Result<Retention, Error> {
        let mut lease = self.engine.lease();
        Ok(lease.partitions.retention(Some(self.name()))?)
    }

    /// Sets how long the partition keeps its old versions, in place of what was set before.
    ///
    /// Versions that fall out of a shorter window are dropped within minutes, for good, and
    /// their blocks are given back. [`Engine::try_retention`] says first how many that would
    /// be. A longer window brings none back. A window that a transaction could outlast is
    /// refused with [`WindowTooShort`](super::PartitionError::WindowTooShort).
    pub fn set_retention(&self, retention: Retention) -> Result<(), Error> {
        let mut lease = self.engine.lease();
        (lease.partitions).set_retention(Some(self.name()), retention)?;
        Ok(())
    }

    /// Which versions can be read now.
    pub fn kept(&self) -> Result<Kept, Error> {
        let mut lease = self.engine.lease();
        // The cut first: the list is then complete up to there.
        let from = (lease.partitions).head_and_bounds(self.name())?.1.cut;
        let (_, mut snapshots) = lease.partitions.snapshots(self.name())?;
        snapshots.retain(|s| s.index < from);
        Ok(Kept { from, snapshots })
    }

    /// Whether the version `head` is not kept any more.
    pub(crate) fn is_reclaimed(&self, head: Head) -> Result<bool, Error> {
        let mut lease = self.engine.lease();
        Ok(lease.partitions.is_reclaimed(self.name(), head)?)
    }

    /// The line and the cut that the partition's last committed entry holds.
    pub(super) fn bounds(&self) -> Result<Bounds, Error> {
        let mut lease = self.engine.lease();
        Ok(lease.partitions.head_and_bounds(self.name())?.1)
    }
}
