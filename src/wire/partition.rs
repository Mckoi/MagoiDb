//! The values that partition messages carry, with their encodings.

use super::{Reader, Time, WireError, Writer};

/// The longest name or type, in bytes.
pub const MAX_NAME: usize = 255;

/// The most bytes of detail a [`CommitRejection::Conflict`] carries.
pub const MAX_DETAIL: usize = 1024;

/// Bytes in one encoded [`LogEntry`].
pub const ENTRY_LEN: usize = 65;

/// The group of a block that belongs to no group. A client that was not told a group writes
/// such blocks, and no partition may use them. Real groups are numbered from 1.
pub const NO_GROUP: u32 = 0;

/// The caps of every tree in a partition. They are fixed when the partition is
/// created, so that every tree in its log, and every tree a client builds on one, has
/// the same shape.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TreeCaps {
    pub max_leaf_size: u32,
    pub max_branch_entries: u16,
    pub max_root_entries: u16,
}

impl TreeCaps {
    /// The shape of [`BTreeConfig::default`](crate::btree::BTreeConfig::default):
    /// 4,096-byte leaves, 102 entries a branch, and a root of up to `2 * MIN`, where
    /// `MIN` is `floor(2 * 102 / 3)`, 68.
    pub const DEFAULT: TreeCaps = TreeCaps {
        max_leaf_size: 4096,
        max_branch_entries: 102,
        max_root_entries: 136,
    };

    pub(crate) fn encode(&self, w: &mut Writer) {
        w.u32(self.max_leaf_size);
        w.u16(self.max_branch_entries);
        w.u16(self.max_root_entries);
    }

    pub(crate) fn decode(r: &mut Reader) -> Result<Self, WireError> {
        Ok(Self {
            max_leaf_size: r.u32()?,
            max_branch_entries: r.u16()?,
            max_root_entries: r.u16()?,
        })
    }
}

/// What every member of a partition holds about it, fixed at creation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PartitionMeta {
    pub name: String,
    /// The partition's type, which selects its merge function. `type` is a keyword.
    pub kind: String,
    pub caps: TreeCaps,
    /// The partition's group. A group is a set of partitions that share block files, and
    /// the partition's trees use blocks of its own group alone.
    pub group: u32,
    /// The group's line when the partition was created (see [`LogEntry::line`]). The first
    /// entry of the partition's log starts from it.
    pub line: u64,
}

impl PartitionMeta {
    pub(crate) fn encode(&self, w: &mut Writer) {
        w.name(&self.name);
        w.name(&self.kind);
        self.caps.encode(w);
        w.u32(self.group);
        w.u64(self.line);
    }

    pub(crate) fn decode(r: &mut Reader) -> Result<Self, WireError> {
        Ok(Self {
            name: r.name()?,
            kind: r.name()?,
            caps: TreeCaps::decode(r)?,
            group: r.u32()?,
            line: r.u64()?,
        })
    }
}

/// What a partition server reports about one partition it holds when it registers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HeldPartition {
    pub partition_id: u64,
    /// The highest epoch it has promised.
    pub promise: u64,
    /// The epoch of its log's last entry, 0 for an empty log.
    pub last_epoch: u64,
    pub length: u64,
    /// Whether it is the partition's primary.
    pub primary: bool,
}

/// Bytes in one encoded [`HeldPartition`].
pub(crate) const HELD_LEN: usize = 33;

impl HeldPartition {
    pub(crate) fn encode(&self, w: &mut Writer) {
        w.u64(self.partition_id);
        w.u64(self.promise);
        w.u64(self.last_epoch);
        w.u64(self.length);
        w.bool(self.primary);
    }

    pub(crate) fn decode(r: &mut Reader) -> Result<Self, WireError> {
        Ok(Self {
            partition_id: r.u64()?,
            promise: r.u64()?,
            last_epoch: r.u64()?,
            length: r.u64()?,
            primary: r.bool()?,
        })
    }
}

/// One entry of a partition's commit log.
///
/// ```text
/// entry:  [index: u64] [epoch: u64] [commit_id: u64] [has root: u8] [root: u128]
///         [time: u64] [line: u64] [cut: u64]
/// ```
///
/// A no-op entry has `commit_id` 0 and repeats the root of the entry before it.
///
/// The line and the cut say what the clean-up of old blocks may delete. An entry normally
/// repeats both from the entry before it. One that moves them raises them, so they never go
/// down.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct LogEntry {
    /// Its position in the log, from 1.
    pub index: u64,
    /// The epoch of the primary that created it.
    pub epoch: u64,
    /// `[client_id: u32] [seq: u32]`, or 0 for a no-op entry.
    pub commit_id: u64,
    /// The tree's root, `None` for the empty tree.
    pub root: Option<u128>,
    /// When the primary added it. It is never earlier than the time of the entry before.
    pub time: Time,
    /// The *line*, a block id. A block below it may be deleted once no kept version uses
    /// it.
    pub line: u64,
    /// The *cut*, the index of an entry. Every version from it on is kept. 0 means that all
    /// are.
    pub cut: u64,
}

/// The line and the cut that a log holds at some entry (see [`LogEntry`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Bounds {
    pub line: u64,
    pub cut: u64,
}

impl LogEntry {
    pub fn is_no_op(&self) -> bool {
        self.commit_id == 0
    }

    pub(crate) fn encode(&self, w: &mut Writer) {
        w.u64(self.index);
        w.u64(self.epoch);
        w.u64(self.commit_id);
        w.bool(self.root.is_some());
        w.u128(self.root.unwrap_or(0));
        w.u64(self.time.0);
        w.u64(self.line);
        w.u64(self.cut);
    }

    pub(crate) fn decode(r: &mut Reader) -> Result<Self, WireError> {
        let index = r.u64()?;
        let epoch = r.u64()?;
        let commit_id = r.u64()?;
        let has_root = r.bool()?;
        let root = r.u128()?;
        if !has_root && root != 0 {
            return Err(WireError::Invalid("an entry with no root has root bits"));
        }
        Ok(Self {
            index,
            epoch,
            commit_id,
            root: has_root.then_some(root),
            time: Time(r.u64()?),
            line: r.u64()?,
            cut: r.u64()?,
        })
    }
}

/// Why a commit was not added.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommitRejection {
    /// The default merge function: the base is not the head. Start again from the
    /// new head.
    Stale,
    /// The type's merge function refused. The detail, at most [`MAX_DETAIL`] bytes,
    /// means what the type says it means.
    Conflict(Vec<u8>),
    /// The base is not an entry of this log.
    UnknownBase,
    /// The base stopped being the head more than `max_base_age` ago.
    BaseTooOld,
    /// The queue is full. Worth sending again, with the same `commit_id`.
    Busy,
    /// The worker could not read or write blocks in time. Worth sending again, with
    /// the same `commit_id`.
    Unavailable,
    /// A later commit from the same client has had its final answer or been queued, and
    /// this one was not added and is not waiting. A primary that knows of the later one
    /// does not evaluate it; the partition plan's implementation note 26 gives the case
    /// a change of primary leaves open.
    Superseded,
    /// The commit's blocks were written for another group than the partition's. The
    /// clean-up of that group could delete them while this partition uses them. Only a
    /// fault in a client causes this.
    WrongGroup,
    /// The commit wrote to a block below the group's line (see [`LogEntry::line`]), so
    /// some of its blocks may be deleted already. Its work began longer ago than
    /// uncommitted work is protected for. Start again from the new head, which writes new
    /// blocks.
    Expired,
}

impl CommitRejection {
    /// Whether the same commit is worth sending again.
    pub fn is_retryable(&self) -> bool {
        matches!(self, CommitRejection::Busy | CommitRejection::Unavailable)
    }

    pub(crate) fn encode(&self, w: &mut Writer) {
        match self {
            CommitRejection::Stale => w.u8(0),
            CommitRejection::Conflict(detail) => {
                w.u8(1);
                w.bytes(detail);
            }
            CommitRejection::UnknownBase => w.u8(2),
            CommitRejection::BaseTooOld => w.u8(3),
            CommitRejection::Busy => w.u8(4),
            CommitRejection::Unavailable => w.u8(5),
            CommitRejection::Superseded => w.u8(6),
            CommitRejection::WrongGroup => w.u8(7),
            CommitRejection::Expired => w.u8(8),
        }
    }

    pub(crate) fn decode(r: &mut Reader) -> Result<Self, WireError> {
        Ok(match r.u8()? {
            0 => CommitRejection::Stale,
            1 => {
                let detail = r.bytes()?;
                if detail.len() > MAX_DETAIL {
                    return Err(WireError::Invalid("a conflict's detail is too long"));
                }
                CommitRejection::Conflict(detail)
            }
            2 => CommitRejection::UnknownBase,
            3 => CommitRejection::BaseTooOld,
            4 => CommitRejection::Busy,
            5 => CommitRejection::Unavailable,
            6 => CommitRejection::Superseded,
            7 => CommitRejection::WrongGroup,
            8 => CommitRejection::Expired,
            _ => return Err(WireError::Invalid("unknown commit rejection")),
        })
    }
}

/// A merge worker's answer to one job.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// Take the proposal's root as it is.
    Accept,
    /// Take this root, which the function built on the head and the worker flushed.
    /// `oldest` is the oldest block the worker stored anything of it in, or `None` if it
    /// stored nothing.
    Merged {
        root: Option<u128>,
        oldest: Option<u64>,
    },
    Reject(CommitRejection),
    /// The worker could not finish the job: a block store error, the time limit, or a
    /// fault in the function.
    Failed,
}

impl Outcome {
    pub(crate) fn encode(&self, w: &mut Writer) {
        match self {
            Outcome::Accept => w.u8(0),
            Outcome::Merged { root, oldest } => {
                w.u8(1);
                w.option_u128(*root);
                w.option_u64(*oldest);
            }
            Outcome::Reject(reason) => {
                w.u8(2);
                reason.encode(w);
            }
            Outcome::Failed => w.u8(3),
        }
    }

    pub(crate) fn decode(r: &mut Reader) -> Result<Self, WireError> {
        Ok(match r.u8()? {
            0 => Outcome::Accept,
            1 => Outcome::Merged {
                root: r.option_u128()?,
                oldest: r.option_u64()?,
            },
            2 => Outcome::Reject(CommitRejection::decode(r)?),
            3 => Outcome::Failed,
            _ => return Err(WireError::Invalid("unknown outcome")),
        })
    }
}
