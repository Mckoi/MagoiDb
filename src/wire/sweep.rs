//! The messages of the sweeper, the part of the system that finds which stored blocks are
//! still in use. A *collector* leads the work for every group of partitions. *Markers* read
//! the partitions for it.

use super::{KeptSnapshot, NodeId, Reader, Retention, RetentionChange, Time, WireError, Writer};
use crate::wire::BlockState;

/// The most allocations one [`Sweep::Used`] carries.
pub const USED_PER_PIECE: usize = 16 << 10;

/// A partition, as the lookup service lists it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListedPartition {
    pub partition_id: u64,
    pub group: u32,
    pub name: String,
    pub retention: Retention,
    /// The snapshots it keeps.
    pub snapshots: SnapshotSpan,
}

/// How many snapshots there are, and the oldest of them. All is 0 if there are none.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SnapshotSpan {
    pub count: u64,
    /// The index of the oldest, and when it was committed.
    pub oldest: u64,
    pub since: Time,
}

impl SnapshotSpan {
    /// The span of `snapshots`, which are in order.
    pub(crate) fn of(snapshots: &[KeptSnapshot]) -> Self {
        let oldest = snapshots.first().copied().unwrap_or_default();
        Self {
            count: snapshots.len() as u64,
            oldest: oldest.index,
            since: oldest.time,
        }
    }

    /// Whether snapshots of this span have been dropped since, if the partition has those of
    /// `now`.
    pub(crate) fn is_behind(self, now: Self) -> bool {
        self.count > 0 && (now.count == 0 || self.oldest < now.oldest)
    }

    pub(super) fn encode(self, w: &mut Writer) {
        w.u64(self.count);
        w.u64(self.oldest);
        w.u64(self.since.0);
    }

    pub(super) fn decode(r: &mut Reader) -> Result<Self, WireError> {
        Ok(Self {
            count: r.u64()?,
            oldest: r.u64()?,
            since: Time(r.u64()?),
        })
    }
}

/// A block, as the lookup service lists it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListedBlock {
    pub block_id: u64,
    pub state: BlockState,
    /// The servers that hold it: those with the sealed file if it is sealed, and otherwise
    /// its whole set.
    pub servers: Vec<NodeId>,
}

/// How far a marker has got with one partition.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Marked {
    /// Entries `1..=through` have been looked at.
    pub through: u64,
    /// The partition's head when the marker last asked.
    pub head: u64,
    /// The last entry looked at whose root differs from the one before it.
    pub version: u64,
    /// The line that the entry `through` holds.
    pub line: u64,
    /// The cut that the partition's last committed entry holds.
    pub cut: u64,
    /// The oldest version whose blocks the marker counts as used. It follows the cut when the
    /// marker is told to [`Rebase`](Sweep::Rebase).
    pub base: u64,
    /// When the version `base` was committed.
    pub since: Time,
    /// How many versions there are from `base` to the last entry looked at. Only entries that
    /// changed something count.
    pub versions: u64,
    /// The snapshots before `base` whose blocks the marker counts as used.
    pub snapshots: SnapshotSpan,
}

/// Where a cut would fall.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Picked {
    /// The oldest version that would be kept, and when it was committed. Both are 0 if none has
    /// been dropped and none would be.
    pub cut: u64,
    pub since: Time,
    /// How many versions would be kept from there on.
    pub left: u64,
    /// How many of the versions kept now would go, snapshots included.
    pub gone: u64,
    /// The snapshots that would be left.
    pub snapshots: SnapshotSpan,
}

/// What a check of one partition found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Checked {
    /// The version checked.
    pub version: u64,
    /// A block that the version uses and no link names. There is one only if the marker is
    /// at fault.
    pub missing: Option<u128>,
    /// The bytes the version takes in blocks.
    pub bytes: u64,
}

/// What the stored bytes of one group are for. Each number counts one copy of the data.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct GroupSpace {
    pub group: u32,
    /// The group's line: a block below it holds nothing of work that can still commit.
    pub line: u64,
    /// Bytes used by the newest version of each partition.
    pub live: u64,
    /// Bytes used by older versions alone.
    pub old: u64,
    /// Bytes no version uses, in blocks that work not yet committed may have written to.
    pub unfinished: u64,
    /// Bytes no version uses, in all other blocks. These can be given back.
    pub dead: u64,
    /// Bytes given back so far. It starts again from 0 if the sweeper's files are lost.
    pub given_back: u64,
    /// When the group was last looked at.
    pub looked_at: Option<Time>,
    /// What keeps the group from being looked at again, if something does.
    pub held_by: Option<String>,
    /// The fault that stopped the group's clean-up for good, if there was one.
    pub stopped: Option<String>,
}

/// How far the sweeper has got with one partition.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PartitionSpace {
    pub name: String,
    pub group: u32,
    /// The partition's head, and how many of its versions have been looked at.
    pub head: u64,
    pub marked: u64,
    /// Bytes used by the newest version, when it was last checked.
    pub live: u64,
    pub retention: Retention,
    /// The oldest version kept, when it was committed, and how many there are from it on. The
    /// first two are 0 while none has been dropped.
    pub kept_from: u64,
    pub since: Time,
    pub versions: u64,
    /// The snapshots kept from before that.
    pub snapshots: SnapshotSpan,
}

/// What a retention does to one partition.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PartitionRetention {
    pub name: String,
    pub retention: Retention,
    pub picked: Picked,
}

/// What the stored bytes of a system are for.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Space {
    pub groups: Vec<GroupSpace>,
    pub partitions: Vec<PartitionSpace>,
}

/// A message to or from the sweeper. A reply repeats the request id of its request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Sweep {
    /// Collector to marker: look at the partition's next versions. The marker answers
    /// `Marked` when it has seen them all, or after a few seconds.
    Mark {
        partition_id: u64,
        name: String,
    },
    Marked(Marked),
    /// Collector to marker: where would the cut fall with this retention, and which snapshots
    /// would be kept? Answered with `Picked`. A cut falls between periods, on the side that
    /// keeps more.
    PickCut {
        partition_id: u64,
        name: String,
        retention: Retention,
    },
    /// `added` are the versions before the new cut that become snapshots, in order. Those with
    /// an index below `drop_before` are not kept any more.
    Picked {
        picked: Picked,
        added: Vec<KeptSnapshot>,
        drop_before: u64,
    },
    /// Collector to marker: stop counting what only the versions before the partition's cut
    /// use, and put the links of old versions into fewer files. Answered with `Rebased`.
    Rebase {
        partition_id: u64,
        name: String,
    },
    /// `dropped` is the highest id of an allocation that may not count as used any more, or
    /// `None` if all still do.
    Rebased {
        marked: Marked,
        dropped: Option<u128>,
    },
    /// Collector to marker: which allocations from `from` up to but not including `to` does
    /// the partition use? Answered with a `Used`, in order of id.
    GetUsed {
        partition_id: u64,
        from: u128,
        to: u128,
    },
    /// The ids of the allocations and their lengths. `line` is the line of the last entry
    /// that the marker has looked at, so the answer lacks nothing below that line. `done`
    /// says that none come after.
    Used {
        used: Vec<(u128, u32)>,
        line: u64,
        done: bool,
    },
    /// Collector to marker: walk the newest version looked at, and check that all it uses is
    /// noted.
    Check {
        partition_id: u64,
    },
    Checked(Checked),
    /// Collector to marker: forget the partition and remove its files. The next `Mark` starts
    /// at its first version. Answered with `Forgotten`.
    Forget {
        partition_id: u64,
    },
    Forgotten,
    /// The marker or the collector could not do what it was asked, for this reason.
    Failed(String),
    /// Asks the collector what the space is used for. With `fresh` it looks at everything
    /// again first.
    GetSpace {
        fresh: bool,
    },
    Space(Space),
    /// Asks the collector to start a group again that a fault has stopped. It answers with a
    /// fresh `Space`, or with `Failed`.
    Restart {
        group: u32,
    },
    /// Asks the collector what the partition `name`, or every partition, would keep if its
    /// retention were changed so. Nothing is changed. It answers with `Retentions`, or with
    /// `Failed`.
    TryRetention {
        name: Option<String>,
        change: RetentionChange,
    },
    Retentions(Vec<PartitionRetention>),
}

impl Marked {
    fn encode(&self, w: &mut Writer) {
        let numbers = [
            self.through,
            self.head,
            self.version,
            self.line,
            self.cut,
            self.base,
            self.since.0,
            self.versions,
        ];
        numbers.into_iter().for_each(|v| w.u64(v));
        self.snapshots.encode(w);
    }

    fn decode(r: &mut Reader) -> Result<Self, WireError> {
        Ok(Self {
            through: r.u64()?,
            head: r.u64()?,
            version: r.u64()?,
            line: r.u64()?,
            cut: r.u64()?,
            base: r.u64()?,
            since: Time(r.u64()?),
            versions: r.u64()?,
            snapshots: SnapshotSpan::decode(r)?,
        })
    }
}

impl Picked {
    fn encode(&self, w: &mut Writer) {
        for v in [self.cut, self.since.0, self.left, self.gone] {
            w.u64(v);
        }
        self.snapshots.encode(w);
    }

    fn decode(r: &mut Reader) -> Result<Self, WireError> {
        Ok(Self {
            cut: r.u64()?,
            since: Time(r.u64()?),
            left: r.u64()?,
            gone: r.u64()?,
            snapshots: SnapshotSpan::decode(r)?,
        })
    }
}

fn text(w: &mut Writer, text: Option<&String>) {
    w.bool(text.is_some());
    if let Some(text) = text {
        w.bytes(text.as_bytes());
    }
}

fn string(r: &mut Reader) -> Result<String, WireError> {
    String::from_utf8(r.bytes()?).map_err(|_| WireError::Invalid("text that is not UTF-8"))
}

fn read_text(r: &mut Reader) -> Result<Option<String>, WireError> {
    Ok(if r.bool()? { Some(string(r)?) } else { None })
}

impl Sweep {
    pub(super) fn encode(&self, w: &mut Writer) {
        match self {
            Sweep::Mark { partition_id, name } => {
                w.u8(0);
                w.u64(*partition_id);
                w.name(name);
            }
            Sweep::Marked(m) => {
                w.u8(1);
                m.encode(w);
            }
            Sweep::GetUsed {
                partition_id,
                from,
                to,
            } => {
                w.u8(2);
                w.u64(*partition_id);
                w.u128(*from);
                w.u128(*to);
            }
            Sweep::Used { used, line, done } => {
                w.u8(3);
                w.u64(*line);
                w.bool(*done);
                w.u32(used.len() as u32);
                for (id, len) in used {
                    w.u128(*id);
                    w.u32(*len);
                }
            }
            Sweep::Check { partition_id } => {
                w.u8(4);
                w.u64(*partition_id);
            }
            Sweep::Checked(c) => {
                w.u8(5);
                w.u64(c.version);
                w.option_u128(c.missing);
                w.u64(c.bytes);
            }
            Sweep::Failed(why) => {
                w.u8(6);
                w.bytes(why.as_bytes());
            }
            Sweep::GetSpace { fresh } => {
                w.u8(7);
                w.bool(*fresh);
            }
            Sweep::Space(space) => {
                w.u8(8);
                w.u32(space.groups.len() as u32);
                for g in &space.groups {
                    w.u32(g.group);
                    for v in [g.line, g.live, g.old, g.unfinished, g.dead, g.given_back] {
                        w.u64(v);
                    }
                    w.option_u64(g.looked_at.map(|t| t.0));
                    text(w, g.held_by.as_ref());
                    text(w, g.stopped.as_ref());
                }
                w.u32(space.partitions.len() as u32);
                for p in &space.partitions {
                    w.name(&p.name);
                    w.u32(p.group);
                    for v in [p.head, p.marked, p.live, p.kept_from, p.since.0, p.versions] {
                        w.u64(v);
                    }
                    p.snapshots.encode(w);
                    p.retention.encode(w);
                }
            }
            Sweep::Restart { group } => {
                w.u8(9);
                w.u32(*group);
            }
            Sweep::Forget { partition_id } => {
                w.u8(10);
                w.u64(*partition_id);
            }
            Sweep::Forgotten => w.u8(11),
            Sweep::PickCut {
                partition_id,
                name,
                retention,
            } => {
                w.u8(12);
                w.u64(*partition_id);
                w.name(name);
                retention.encode(w);
            }
            Sweep::Picked {
                picked,
                added,
                drop_before,
            } => {
                w.u8(13);
                picked.encode(w);
                w.u64(*drop_before);
                KeptSnapshot::encode_all(added, w);
            }
            Sweep::Rebase { partition_id, name } => {
                w.u8(14);
                w.u64(*partition_id);
                w.name(name);
            }
            Sweep::Rebased { marked, dropped } => {
                w.u8(15);
                marked.encode(w);
                w.option_u128(*dropped);
            }
            Sweep::TryRetention { name, change } => {
                w.u8(16);
                text(w, name.as_ref());
                change.encode(w);
            }
            Sweep::Retentions(retentions) => {
                w.u8(17);
                w.u32(retentions.len() as u32);
                for p in retentions {
                    w.name(&p.name);
                    p.retention.encode(w);
                    p.picked.encode(w);
                }
            }
        }
    }

    pub(super) fn decode(r: &mut Reader) -> Result<Self, WireError> {
        Ok(match r.u8()? {
            0 => Sweep::Mark {
                partition_id: r.u64()?,
                name: r.name()?,
            },
            1 => Sweep::Marked(Marked::decode(r)?),
            2 => Sweep::GetUsed {
                partition_id: r.u64()?,
                from: r.u128()?,
                to: r.u128()?,
            },
            3 => {
                let line = r.u64()?;
                let done = r.bool()?;
                let n = r.count(20)?;
                let used = (0..n).map(|_| Ok((r.u128()?, r.u32()?)));
                Sweep::Used {
                    used: used.collect::<Result<_, WireError>>()?,
                    line,
                    done,
                }
            }
            4 => Sweep::Check {
                partition_id: r.u64()?,
            },
            5 => Sweep::Checked(Checked {
                version: r.u64()?,
                missing: r.option_u128()?,
                bytes: r.u64()?,
            }),
            6 => Sweep::Failed(string(r)?),
            7 => Sweep::GetSpace { fresh: r.bool()? },
            8 => {
                let groups = (0..r.count(55)?).map(|_| {
                    Ok(GroupSpace {
                        group: r.u32()?,
                        line: r.u64()?,
                        live: r.u64()?,
                        old: r.u64()?,
                        unfinished: r.u64()?,
                        dead: r.u64()?,
                        given_back: r.u64()?,
                        looked_at: r.option_u64()?.map(Time),
                        held_by: read_text(r)?,
                        stopped: read_text(r)?,
                    })
                });
                let groups = groups.collect::<Result<_, WireError>>()?;
                let partitions = (0..r.count(95)?).map(|_| {
                    Ok(PartitionSpace {
                        name: r.name()?,
                        group: r.u32()?,
                        head: r.u64()?,
                        marked: r.u64()?,
                        live: r.u64()?,
                        kept_from: r.u64()?,
                        since: Time(r.u64()?),
                        versions: r.u64()?,
                        snapshots: SnapshotSpan::decode(r)?,
                        retention: Retention::decode(r)?,
                    })
                });
                let partitions = partitions.collect::<Result<_, WireError>>()?;
                Sweep::Space(Space { groups, partitions })
            }
            9 => Sweep::Restart { group: r.u32()? },
            10 => Sweep::Forget {
                partition_id: r.u64()?,
            },
            11 => Sweep::Forgotten,
            12 => Sweep::PickCut {
                partition_id: r.u64()?,
                name: r.name()?,
                retention: Retention::decode(r)?,
            },
            13 => Sweep::Picked {
                picked: Picked::decode(r)?,
                drop_before: r.u64()?,
                added: KeptSnapshot::decode_all(r)?,
            },
            14 => Sweep::Rebase {
                partition_id: r.u64()?,
                name: r.name()?,
            },
            15 => Sweep::Rebased {
                marked: Marked::decode(r)?,
                dropped: r.option_u128()?,
            },
            16 => Sweep::TryRetention {
                name: read_text(r)?,
                change: RetentionChange::decode(r)?,
            },
            17 => {
                let retentions = (0..r.count(50)?).map(|_| {
                    Ok(PartitionRetention {
                        name: r.name()?,
                        retention: Retention::decode(r)?,
                        picked: Picked::decode(r)?,
                    })
                });
                Sweep::Retentions(retentions.collect::<Result<_, WireError>>()?)
            }
            _ => return Err(WireError::Invalid("an unknown message of the sweeper")),
        })
    }
}
