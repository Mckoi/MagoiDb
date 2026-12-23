//! The messages of the sweeper, the part of the system that finds which stored blocks are
//! still in use. A *collector* leads the work for every group of partitions. *Markers* read
//! the partitions for it.

use super::{NodeId, Reader, Time, WireError, Writer};
use crate::wire::BlockState;

/// The most allocations one [`Sweep::Used`] carries.
pub const USED_PER_PIECE: usize = 16 << 10;

/// A partition, as the lookup service lists it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListedPartition {
    pub partition_id: u64,
    pub group: u32,
    pub name: String,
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
    /// Collector to marker: which allocations at `from` or above does the partition use?
    /// Answered with a `Used`, in order of id.
    GetUsed {
        partition_id: u64,
        from: u128,
    },
    /// The ids of the allocations and their lengths. `done` says that none come after.
    Used {
        used: Vec<(u128, u32)>,
        done: bool,
    },
    /// Collector to marker: walk the newest version looked at, and check that all it uses is
    /// noted.
    Check {
        partition_id: u64,
    },
    Checked(Checked),
    /// The marker could not do what it was asked, for this reason.
    Failed(String),
    /// Asks the collector what the space is used for. With `fresh` it looks at everything
    /// again first.
    GetSpace {
        fresh: bool,
    },
    Space(Space),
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
                for v in [m.through, m.head, m.version, m.line] {
                    w.u64(v);
                }
            }
            Sweep::GetUsed { partition_id, from } => {
                w.u8(2);
                w.u64(*partition_id);
                w.u128(*from);
            }
            Sweep::Used { used, done } => {
                w.u8(3);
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
                    for v in [g.line, g.live, g.old, g.unfinished, g.dead] {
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
                    for v in [p.head, p.marked, p.live] {
                        w.u64(v);
                    }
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
            1 => Sweep::Marked(Marked {
                through: r.u64()?,
                head: r.u64()?,
                version: r.u64()?,
                line: r.u64()?,
            }),
            2 => Sweep::GetUsed {
                partition_id: r.u64()?,
                from: r.u128()?,
            },
            3 => {
                let done = r.bool()?;
                let n = r.count(20)?;
                let used = (0..n).map(|_| Ok((r.u128()?, r.u32()?)));
                Sweep::Used {
                    used: used.collect::<Result<_, WireError>>()?,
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
                let groups = (0..r.count(47)?).map(|_| {
                    Ok(GroupSpace {
                        group: r.u32()?,
                        line: r.u64()?,
                        live: r.u64()?,
                        old: r.u64()?,
                        unfinished: r.u64()?,
                        dead: r.u64()?,
                        looked_at: r.option_u64()?.map(Time),
                        held_by: read_text(r)?,
                        stopped: read_text(r)?,
                    })
                });
                let groups = groups.collect::<Result<_, WireError>>()?;
                let partitions = (0..r.count(30)?).map(|_| {
                    Ok(PartitionSpace {
                        name: r.name()?,
                        group: r.u32()?,
                        head: r.u64()?,
                        marked: r.u64()?,
                        live: r.u64()?,
                    })
                });
                let partitions = partitions.collect::<Result<_, WireError>>()?;
                Sweep::Space(Space { groups, partitions })
            }
            _ => return Err(WireError::Invalid("an unknown message of the sweeper")),
        })
    }
}
