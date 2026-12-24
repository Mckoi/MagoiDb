//! Reshaping: a system of one whole shape made from a stopped system of another, in a
//! new directory (`docs/single-server-plan.md`, section 8; `docs/operators/operations.md`).
//!
//! A reshape runs with the source stopped (it takes the source's lock), reads the
//! source without changing it, and writes a new directory, which gets its shape file
//! last: a reshape that stops part way leaves the source as it was and a target that
//! neither [`Engine::local`](super::Engine::local) nor another reshape will take. It goes
//! between whole shapes only, in which every server of a kind holds everything of that
//! kind, so every target server gets every block and every partition.
//!
//! What it copies:
//!
//! - **Each block.** A sealed file that passes its whole-file check, the version the
//!   journal records if it records one; otherwise the union of the source servers'
//!   open files, frozen if any copy is and incomplete only if every copy is. If that is
//!   incomplete or there is none, a sound sealed file of another version is taken, the
//!   longest if there are several. A system stopped while a block was being rewritten
//!   may hold only such a file: either the old one or the new one, and both hold all that
//!   is still used. Two copies
//!   of one allocation that differ are refused, and so is a block being sealed or
//!   sealed with nothing to copy. An open block with no file anywhere was never
//!   written (the lookup service creates its open pool's blocks before any client
//!   writes to them), and is not copied. Nor is a block that was freed.
//! - **Each partition.** The most advanced log among its members' (the later epoch of
//!   the last entry, then the longer log), from at least a majority of them. A
//!   partition the journal never appointed a primary for has no entries, and its
//!   members create their logs only when they first hear from the lookup service, so
//!   where fewer than a majority have one it gets a new log, its `Meta` record alone.
//! - **The lookup journal.** The source's valid records, then a `BlockServers` and a
//!   `PartitionMembers` record for every block and partition, a `Sealed` for each block
//!   whose copy is another version than the one recorded, a `CopyHeld` for each
//!   target server given a block's sealed version, and an `EpochStarted` for every
//!   partition above every epoch and promise seen, so that the target elects a primary
//!   for each when it starts.
//!
//! Then it reads the target back and checks it, and writes its shape file.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};

use super::Error;
use super::local::{FIRST_BLOCK_SERVER, FIRST_PARTITION_SERVER, lock_dir};
use super::shape::{self, LOOKUP_DIR, Shape};
use crate::block_server::files::{self as block_files, FileEntry, OpenFile, ServerFiles};
use crate::lookup::{
    BlockSummary, JOURNAL_FILE, LookupService, PartitionSummary, Record, framed, majority,
    read_journal,
};
use crate::partition::{
    LogFile, OLD_EXTENSION, TEMPORARY_EXTENSION, check_old_file, copy_old_file, log_file_name,
    new_log_file, read_log_file, write_log_file,
};
use crate::service::names;
use crate::wire::{BlockState, LogEntry, NodeId};

/// What a reshape did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reshaped {
    pub from: Shape,
    pub to: Shape,
    /// Blocks copied as a sealed file.
    pub sealed_blocks: usize,
    /// Blocks copied as the union of the source's open files. Open blocks no server
    /// has a file for, never written, are counted in neither.
    pub open_blocks: usize,
    pub partitions: usize,
    /// Entries in the logs copied, one log for each partition.
    pub entries: u64,
    /// Bytes written to the target, every copy counted.
    pub bytes_written: u64,
    /// Source files not copied: sealed files set aside as damaged (`.corrupt`), sealed
    /// files part way through being written, copies the journal does not record, block
    /// files of blocks it does not know or that were freed, and logs of partitions it does
    /// not know.
    pub left_behind: Vec<PathBuf>,
}

impl fmt::Display for Reshaped {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(f, "from: {}", self.from)?;
        writeln!(f, "to:   {}", self.to)?;
        writeln!(
            f,
            "copied {} sealed blocks and {} open ones, and {} partitions ({} log entries); \
             {} bytes written",
            self.sealed_blocks, self.open_blocks, self.partitions, self.entries, self.bytes_written
        )?;
        if self.left_behind.is_empty() {
            write!(f, "left behind: nothing")
        } else {
            write!(f, "left behind:")?;
            for path in &self.left_behind {
                write!(f, "\n  {}", path.display())?;
            }
            Ok(())
        }
    }
}

/// The shape a directory records, and whether its journal fits it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShapeReport {
    pub shape: Shape,
    pub blocks: usize,
    pub partitions: usize,
    /// Where the journal does not fit the shape: a block's set or a partition's members
    /// of another size, or naming a server the shape does not have.
    pub misfits: Vec<String>,
}

impl ShapeReport {
    /// Whether the journal fits the shape.
    pub fn fits(&self) -> bool {
        self.misfits.is_empty()
    }
}

impl fmt::Display for ShapeReport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(f, "shape: {}", self.shape)?;
        writeln!(
            f,
            "whole: {}",
            if self.shape.is_whole() { "yes" } else { "no" }
        )?;
        write!(
            f,
            "journal: {} blocks, {} partitions, ",
            self.blocks, self.partitions
        )?;
        if self.fits() {
            write!(f, "fits the shape")
        } else {
            write!(f, "does not fit the shape:")?;
            for misfit in &self.misfits {
                write!(f, "\n  {misfit}")?;
            }
            Ok(())
        }
    }
}

/// The shape recorded in `dir`, a system's directory, and whether its journal fits it:
/// every block's set and every partition's members of the shape's size, naming only
/// the shape's servers. It changes nothing, and may be read while the system runs.
/// Every failure is an [`Error::Io`]; a directory with no shape file is `NotFound`. A
/// directory with a shape file, no journal and no server files, a system stopped
/// before its lookup service first opened, holds no blocks and no partitions; with no
/// journal and a server's files, the journal was lost (`InvalidData`).
pub fn shape_of(dir: impl AsRef<Path>) -> Result<ShapeReport, Error> {
    report(dir.as_ref()).map_err(Error::Io)
}

fn report(dir: &Path) -> io::Result<ShapeReport> {
    let shape = shape::read(dir)?.ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::NotFound,
            format!("{} has no shape file", dir.display()),
        )
    })?;
    let layout = Layout::local(dir, shape);
    let (blocks, partitions) = summaries(&layout)?;
    Ok(ShapeReport {
        shape,
        blocks: blocks.len(),
        partitions: partitions.len(),
        misfits: misfits(&layout, shape, &blocks, &partitions),
    })
}

/// Makes `target`, a new system of shape `to`, from the stopped system in `source`,
/// which it reads and does not change. Both shapes must be whole: every server of a
/// kind holding everything of that kind. A reshape to the same shape is a checked
/// copy.
///
/// Refused, each with nothing written: a source that is running (`ResourceBusy`),
/// that has no shape file or a damaged one, whose shape is not whole, whose journal is
/// missing while a server's directory holds files, or whose journal does not fit its
/// shape; a target that exists and is not empty
/// (`AlreadyExists`); a shape `to` that is not whole or has no server of a kind
/// (`InvalidInput`). Refused part way, leaving a target with no shape file to delete:
/// a block with no sound sealed file and no open file, two copies of one allocation
/// that differ, or a partition once given a primary with logs from fewer than a
/// majority of its members (`InvalidData`). Every failure is an [`Error::Io`].
pub fn reshape(
    source: impl AsRef<Path>,
    target: impl AsRef<Path>,
    to: Shape,
) -> Result<Reshaped, Error> {
    reshape_dirs(source.as_ref(), target.as_ref(), to, Step::Done).map_err(Error::Io)
}

/// Where each step of a reshape ends, so that a test can stop it after any one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Step {
    /// The source's lock is taken and the target found missing or empty: nothing is
    /// written yet.
    Checked = 1,
    /// The source's journal is replayed and fits its shape, and the target is taken:
    /// its directory, its lookup service's directory and its lock.
    Replayed,
    /// Each block's copy is settled.
    Settled,
    /// The block files are written.
    Blocks,
    /// The logs are written.
    Logs,
    /// The journal is written.
    Journal,
    /// The target is read back and checked.
    Verified,
    /// The shape file is written: the reshape is done.
    Done,
}

/// A reshape between two systems laid out as [`Engine::local`](super::Engine::local)
/// lays one out, stopped after `until`.
pub(crate) fn reshape_dirs(
    source: &Path,
    target: &Path,
    to: Shape,
    until: Step,
) -> io::Result<Reshaped> {
    let from = source_shape(source)?;
    check_target_shape(to)?;
    run(
        &Layout::local(source, from),
        from,
        &Layout::local(target, to),
        to,
        until,
    )
}

/// The shape `source` records, which must be whole.
fn source_shape(source: &Path) -> io::Result<Shape> {
    let from = shape::read(source)?.ok_or_else(|| {
        invalid_data(format!(
            "{} has no shape file: it holds no system, or one whose reshape did not finish",
            source.display()
        ))
    })?;
    if !from.is_whole() {
        return Err(invalid_input(format!(
            "{} is a system of {from}, which is not a whole shape: only whole shapes can be \
             reshaped",
            source.display()
        )));
    }
    Ok(from)
}

fn check_target_shape(to: Shape) -> io::Result<()> {
    if !to.is_whole() || to.block_servers == 0 || to.partition_servers == 0 {
        return Err(invalid_input(format!(
            "{to} is not a whole shape with at least one server of each kind"
        )));
    }
    Ok(())
}

/// Where a system's parts are: the lookup service's directory, and each server's
/// address and directory.
#[derive(Debug, Clone)]
pub(crate) struct Layout {
    pub(crate) dir: PathBuf,
    pub(crate) lookup: PathBuf,
    pub(crate) block_servers: Vec<(NodeId, PathBuf)>,
    pub(crate) partition_servers: Vec<(NodeId, PathBuf)>,
}

impl Layout {
    /// A system of `shape` in `dir`, as [`Engine::local`](super::Engine::local) lays it
    /// out: `block-i` for the block server at `1 + i`, `partition-i` for the partition
    /// server at `2^16 + i`.
    pub(crate) fn local(dir: &Path, shape: Shape) -> Self {
        Self {
            dir: dir.to_path_buf(),
            lookup: dir.join(LOOKUP_DIR),
            block_servers: (0..shape.block_servers as u64)
                .map(|i| {
                    (
                        NodeId(FIRST_BLOCK_SERVER + i),
                        dir.join(format!("block-{i}")),
                    )
                })
                .collect(),
            partition_servers: (0..shape.partition_servers as u64)
                .map(|i| {
                    (
                        NodeId(FIRST_PARTITION_SERVER + i),
                        dir.join(format!("partition-{i}")),
                    )
                })
                .collect(),
        }
    }

    fn block_ids(&self) -> Vec<NodeId> {
        self.block_servers.iter().map(|(id, _)| *id).collect()
    }

    fn partition_ids(&self) -> Vec<NodeId> {
        self.partition_servers.iter().map(|(id, _)| *id).collect()
    }

    fn partition_dir(&self, id: NodeId) -> Option<&Path> {
        self.partition_servers
            .iter()
            .find(|(s, _)| *s == id)
            .map(|(_, dir)| dir.as_path())
    }
}

/// Where the journal does not fit `shape` laid out as `layout`.
fn misfits(
    layout: &Layout,
    shape: Shape,
    blocks: &[BlockSummary],
    partitions: &[PartitionSummary],
) -> Vec<String> {
    let block_ids = layout.block_ids();
    let partition_ids = layout.partition_ids();
    let mut out = Vec::new();
    for b in blocks {
        let unique: BTreeSet<NodeId> = b.servers.iter().copied().collect();
        if b.servers.len() != shape.replication
            || unique.len() != b.servers.len()
            || b.servers.iter().any(|s| !block_ids.contains(s))
        {
            out.push(format!("block {}: set {:?}", b.block_id, b.servers));
        }
    }
    for p in partitions {
        let unique: BTreeSet<NodeId> = p.members.iter().copied().collect();
        if p.members.len() != shape.partition_replication
            || unique.len() != p.members.len()
            || p.members.iter().any(|m| !partition_ids.contains(m))
        {
            out.push(format!(
                "partition {} ({}): members {:?}",
                p.partition_id, p.meta.name, p.members
            ));
        }
    }
    out
}

/// What every target server gets of one block: settled in step 3, read again and
/// written in step 4, and checked in step 7. Only the files' names, versions and ids
/// are held, so that a system larger than memory can be reshaped.
enum Copy {
    /// The sealed file at `from`, the version `length` and `checksum` name.
    Sealed {
        from: PathBuf,
        length: u64,
        checksum: u32,
    },
    /// The union of the open files at `from`. It holds the block's group, the flags, and
    /// the id and checksum of each allocation in order.
    Open {
        group: u32,
        from: Vec<PathBuf>,
        frozen: bool,
        incomplete: bool,
        ids: Vec<(u32, u32, u32)>,
    },
    /// Nothing: an open block no server has created, since the lookup service creates
    /// the blocks of its open pool before any client writes to them, and a client
    /// creates a block on its servers when it first writes there.
    Unwritten,
}

/// One partition's copy: the log chosen, and the highest promise of any log read.
struct LogCopy {
    log: LogFile,
    bytes: Vec<u8>,
    /// The log file it was read from, beside which its old file is, if it has one.
    from: Option<PathBuf>,
    highest_promise: u64,
}

/// The steps of section 8, on two layouts, stopped after `until`.
pub(crate) fn run(
    source: &Layout,
    from: Shape,
    target: &Layout,
    to: Shape,
    until: Step,
) -> io::Result<Reshaped> {
    // 1. The source's lock and the target's refusal, which need no reading.
    let _source_lock = lock_dir(&source.dir)?;
    check_target(&target.dir)?;
    let mut done = Reshaped {
        from,
        to,
        sealed_blocks: 0,
        open_blocks: 0,
        partitions: 0,
        entries: 0,
        bytes_written: 0,
        left_behind: Vec::new(),
    };
    if until == Step::Checked {
        return Ok(done);
    }

    // 2. The source's journal, read only, which must fit its shape; then the target is
    // taken, so that every refusal so far leaves nothing written.
    let (blocks, partitions) = summaries(source)?;
    let misfit = misfits(source, from, &blocks, &partitions);
    if !misfit.is_empty() {
        return Err(invalid_data(format!(
            "the journal in {} does not fit its shape, {from}: {}",
            source.dir.display(),
            misfit.join("; ")
        )));
    }
    let (records, journal_bytes) = read_journal(&source.lookup.join(JOURNAL_FILE))?;
    // A member appends an entry only once a primary is appointed, which the lookup
    // service journals before it tells the member.
    let appointed: BTreeSet<u64> = records
        .iter()
        .filter_map(|r| match r {
            Record::PrimaryAppointed { partition_id, .. } => Some(*partition_id),
            _ => None,
        })
        .collect();
    let _target_lock = take_target(&target.dir)?;
    if until == Step::Replayed {
        return Ok(done);
    }

    // 3. Each block's copy.
    let servers: Vec<ServerFiles> = source
        .block_servers
        .iter()
        .map(|(_, dir)| block_files::list(dir))
        .collect::<io::Result<_>>()?;
    let known: BTreeSet<u64> = blocks.iter().map(|b| b.block_id).collect();
    for files in &servers {
        done.left_behind.extend(files.corrupt.iter().cloned());
        done.left_behind.extend(files.temporary.iter().cloned());
        for (block_id, f) in &files.blocks {
            if !known.contains(block_id) {
                done.left_behind.extend(f.open.iter().cloned());
                done.left_behind.extend(f.sealed.iter().cloned());
            }
        }
    }
    let mut copies: Vec<(u64, Copy)> = Vec::with_capacity(blocks.len());
    for b in &blocks {
        copies.push((
            b.block_id,
            settle_block(b, &servers, &mut done.left_behind)?,
        ));
    }
    if until == Step::Settled {
        return Ok(done);
    }

    // 4. Every block on every target block server, a block at a time, and the cut-off
    // of the first source server.
    let existing_below = servers.first().and_then(|f| f.existing_below);
    for (_, dir) in &target.block_servers {
        names::create_dirs(dir)?;
        if let Some(below) = existing_below {
            block_files::write_existing_below(dir, below)?;
        }
    }
    for (block_id, copy) in &copies {
        match copy {
            Copy::Sealed { from, length, .. } => {
                for (_, dir) in &target.block_servers {
                    copy_synced(from, &block_files::sealed_path(dir, *block_id))?;
                    done.bytes_written += length;
                }
            }
            Copy::Open {
                from, ids, group, ..
            } => {
                let file = union_of(*block_id, *group, from)?;
                if ids_of(&file) != *ids {
                    return Err(invalid_data(format!(
                        "block {block_id}: its open files changed while the reshape ran"
                    )));
                }
                for (_, dir) in &target.block_servers {
                    let path = block_files::open_path(dir, *block_id);
                    block_files::write_open(&path, *block_id, &file)?;
                    done.bytes_written += block_files::open_file_len(&file);
                }
            }
            Copy::Unwritten => {}
        }
    }
    for (_, dir) in &target.block_servers {
        names::sync_dir(dir, true)?;
    }
    done.sealed_blocks = copies
        .iter()
        .filter(|(_, c)| matches!(c, Copy::Sealed { .. }))
        .count();
    done.open_blocks = copies
        .iter()
        .filter(|(_, c)| matches!(c, Copy::Open { .. }))
        .count();
    if until == Step::Blocks {
        return Ok(done);
    }

    // 5. Each partition's most advanced log, on every target partition server.
    let mut logs: Vec<(u64, LogCopy)> = Vec::with_capacity(partitions.len());
    for p in &partitions {
        let ever_appointed = appointed.contains(&p.partition_id);
        logs.push((p.partition_id, choose_log(source, p, ever_appointed)?));
    }
    let known: BTreeSet<u64> = partitions.iter().map(|p| p.partition_id).collect();
    for (_, dir) in &source.partition_servers {
        let Ok(entries) = std::fs::read_dir(dir) else {
            continue;
        };
        for entry in entries {
            let path = entry?.path();
            let id = crate::partition::partition_id_of(&path, crate::partition::LOG_EXTENSION)
                .or_else(|| crate::partition::partition_id_of(&path, TEMPORARY_EXTENSION))
                .or_else(|| crate::partition::partition_id_of(&path, OLD_EXTENSION));
            if id.is_some_and(|id| !known.contains(&id)) {
                done.left_behind.push(path);
            }
        }
    }
    for (_, dir) in &target.partition_servers {
        names::create_dirs(dir)?;
        for (partition_id, copy) in &logs {
            let path = dir.join(log_file_name(*partition_id));
            // The old entries first, so that a log never names a start its old file
            // does not hold.
            if let Some(from) = &copy.from {
                done.bytes_written += copy_old_file(from, &path, &copy.log)?;
            }
            write_log_file(&path, &copy.bytes)?;
            done.bytes_written += copy.bytes.len() as u64;
        }
    }
    done.partitions = logs.len();
    done.entries = logs.iter().map(|(_, c)| c.log.len()).sum();
    if until == Step::Logs {
        return Ok(done);
    }

    // 6. The journal: the source's records, then the target's sets, members, copies and
    // epochs.
    let target_blocks = target.block_ids();
    let target_members = target.partition_ids();
    let mut journal = journal_bytes;
    for (b, (_, copy)) in blocks.iter().zip(&copies) {
        journal.extend(framed(&Record::BlockServers {
            block_id: b.block_id,
            servers: target_blocks.clone(),
        }));
        let mut sealed_now = false;
        let mut new_version = false;
        if let (
            BlockState::Sealed { .. },
            &Copy::Sealed {
                length, checksum, ..
            },
        ) = (b.state, copy)
        {
            sealed_now = true;
            new_version = b.state != (BlockState::Sealed { length, checksum });
            if new_version {
                // This forgets the holders of the version before.
                journal.extend(framed(&Record::Sealed {
                    block_id: b.block_id,
                    length,
                    checksum,
                }));
            }
        }
        for &server in &target_blocks {
            let holder = b.holders.contains(&server) && !new_version;
            if sealed_now && !holder {
                journal.extend(framed(&Record::CopyHeld {
                    block_id: b.block_id,
                    server,
                }));
            } else if !sealed_now && holder {
                // The copy the journal records is not the one this server was given.
                journal.extend(framed(&Record::CopyLost {
                    block_id: b.block_id,
                    server,
                }));
            }
        }
    }
    for (p, (_, copy)) in partitions.iter().zip(&logs) {
        journal.extend(framed(&Record::PartitionMembers {
            partition_id: p.partition_id,
            members: target_members.clone(),
        }));
        journal.extend(framed(&Record::EpochStarted {
            partition_id: p.partition_id,
            epoch: p.epoch.max(copy.highest_promise) + 1,
        }));
    }
    names::create_dirs(&target.lookup)?;
    write_synced(&target.lookup.join(JOURNAL_FILE), &journal)?;
    // Every name in the target is durable before the shape file says it is a system,
    // and so before the operator may delete the source.
    names::sync_dir(&target.lookup, true)?;
    names::sync_dir(&target.dir, true)?;
    done.bytes_written += journal.len() as u64;
    if until == Step::Journal {
        return Ok(done);
    }

    // 7. The target, read back.
    verify(target, to, &copies, &logs)?;
    if until == Step::Verified {
        return Ok(done);
    }

    // 8. The shape file, last.
    shape::write(&target.dir, to)?;
    Ok(done)
}

/// Refuses a target directory that exists and is not empty.
fn check_target(dir: &Path) -> io::Result<()> {
    match std::fs::read_dir(dir) {
        Ok(mut entries) => match entries.next() {
            Some(_) => Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!("{} exists and is not empty", dir.display()),
            )),
            None => Ok(()),
        },
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err),
    }
}

/// Creates the target directory, which must be missing or empty, with its lookup
/// service's directory, so that a target left part way, with no shape file, is one
/// `Engine::local` refuses, and takes its lock, so that nothing starts a system in it
/// meanwhile. The lookup service's directory is durable before anything else is
/// written: without its name, `Engine::local` would take what is there for a new system.
fn take_target(dir: &Path) -> io::Result<File> {
    check_target(dir)?;
    names::create_dirs_synced(&dir.join(LOOKUP_DIR))?;
    lock_dir(dir)
}

/// The blocks and partitions the journal of the system laid out as `layout` records.
/// A system with no journal and no server files stopped before its lookup service
/// first opened (which creates the file, and comes before any server starts), and
/// holds nothing. One with no journal and a server's files has lost its journal, and
/// is refused (`InvalidData`).
fn summaries(layout: &Layout) -> io::Result<(Vec<BlockSummary>, Vec<PartitionSummary>)> {
    let journal = layout.lookup.join(JOURNAL_FILE);
    if journal.try_exists()? {
        let service = LookupService::read_only(&layout.lookup)?;
        return Ok((service.block_summaries(), service.partition_summaries()));
    }
    for (_, dir) in layout.block_servers.iter().chain(&layout.partition_servers) {
        match std::fs::read_dir(dir) {
            Ok(mut entries) => {
                if entries.next().is_some() {
                    return Err(invalid_data(format!(
                        "{} is missing, and {} holds files: the journal was lost",
                        journal.display(),
                        dir.display()
                    )));
                }
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(err),
        }
    }
    Ok((Vec::new(), Vec::new()))
}

/// What every target server gets of block `b`.
fn settle_block(
    b: &BlockSummary,
    servers: &[ServerFiles],
    left_behind: &mut Vec<PathBuf>,
) -> io::Result<Copy> {
    let recorded = match b.state {
        BlockState::Sealed { length, checksum } => Some((length, checksum)),
        _ => None,
    };
    // A sound sealed file, of the version the journal records if it records one. A sound
    // one of another version is kept in mind: its length, and the rest of what names it.
    let mut other: Option<(u64, u32, PathBuf)> = None;
    for files in servers {
        let Some(path) = files
            .blocks
            .get(&b.block_id)
            .and_then(|f| f.sealed.as_ref())
        else {
            continue;
        };
        match block_files::check_sealed(path, b.block_id) {
            Ok((length, checksum)) if recorded.is_none_or(|v| v == (length, checksum)) => {
                left_behind.extend(other.map(|(.., path)| path));
                return Ok(Copy::Sealed {
                    from: path.clone(),
                    length,
                    checksum,
                });
            }
            Ok((length, checksum)) => {
                let found = (length, checksum, path.clone());
                match &mut other {
                    Some(longest) if longest.0 < length => {
                        left_behind.push(std::mem::replace(longest, found).2);
                    }
                    Some(_) => left_behind.push(found.2),
                    None => other = Some(found),
                }
            }
            Err(err) if err.kind() == io::ErrorKind::InvalidData => left_behind.push(path.clone()),
            Err(err) => return Err(err),
        }
    }
    // Otherwise the union of the open files: those a server could open.
    let mut from = Vec::new();
    for files in servers {
        let Some(path) = files.blocks.get(&b.block_id).and_then(|f| f.open.as_ref()) else {
            continue;
        };
        match block_files::read_open(path, b.block_id) {
            Ok(_) => from.push(path.clone()),
            Err(err) if err.kind() == io::ErrorKind::InvalidData => left_behind.push(path.clone()),
            Err(err) => return Err(err),
        }
    }
    let union = (!from.is_empty())
        .then(|| union_of(b.block_id, b.group, &from))
        .transpose()?;
    match (union, other) {
        // Open files that lack nothing hold all that any sealed file does.
        (Some(union), other) if !union.incomplete || other.is_none() => {
            left_behind.extend(other.map(|(.., path)| path));
            Ok(Copy::Open {
                group: b.group,
                ids: ids_of(&union),
                frozen: union.frozen,
                incomplete: union.incomplete,
                from,
            })
        }
        (_, Some((length, checksum, from))) => Ok(Copy::Sealed {
            from,
            length,
            checksum,
        }),
        _ if b.state == BlockState::Open => Ok(Copy::Unwritten),
        _ => Err(invalid_data(format!(
            "block {}: no sound sealed file and no open file on any server",
            b.block_id
        ))),
    }
}

/// The union of the open files at `paths`, which are copies of block `block_id` of
/// `group`. It holds every allocation that any copy holds whole. It is frozen if any copy
/// is, and incomplete only if every copy is. Two copies of one allocation that differ are
/// refused.
fn union_of(block_id: u64, group: u32, paths: &[PathBuf]) -> io::Result<OpenFile> {
    let mut union: BTreeMap<(u32, u32), FileEntry> = BTreeMap::new();
    let mut frozen = false;
    let mut incomplete = true;
    for path in paths {
        let file = block_files::read_open(path, block_id)?;
        frozen |= file.frozen;
        incomplete &= file.incomplete;
        for entry in file.entries {
            match union.get(&(entry.client_id, entry.seq)) {
                Some(have) if have.checksum != entry.checksum => {
                    return Err(invalid_data(format!(
                        "block {block_id}: two copies of allocation ({}, {}) differ",
                        entry.client_id, entry.seq
                    )));
                }
                Some(_) => {}
                None => {
                    union.insert((entry.client_id, entry.seq), entry);
                }
            }
        }
    }
    Ok(OpenFile {
        group,
        frozen,
        incomplete,
        entries: union.into_values().collect(),
    })
}

/// The id and checksum of each allocation of an open file, in order.
fn ids_of(file: &OpenFile) -> Vec<(u32, u32, u32)> {
    file.entries
        .iter()
        .map(|e| (e.client_id, e.seq, e.checksum))
        .collect()
}

/// Copies the file at `from` to a new file at `to`, synced, its name left for the
/// caller to make durable.
fn copy_synced(from: &Path, to: &Path) -> io::Result<()> {
    if to.exists() {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!("{} exists", to.display()),
        ));
    }
    std::fs::copy(from, to)?;
    names::created(to);
    std::fs::OpenOptions::new().write(true).open(to)?.sync_all()
}

/// The most advanced log among partition `p`'s members': the later epoch of the last
/// entry, then the longer log, then the first member. A member whose log is missing or
/// damaged has none, and so does one whose old file is missing, damaged in any entry
/// or out of step with its log (read whole, a piece at a time, `check_old_file`); a
/// majority must have one, unless the journal never appointed a
/// primary for `p` (`ever_appointed` false) and no log read holds an entry. Then no
/// member ever held one, and the copy is a new log, its `Meta` record alone, as a
/// member creates one when it first hears of the partition.
fn choose_log(source: &Layout, p: &PartitionSummary, ever_appointed: bool) -> io::Result<LogCopy> {
    let mut found: Vec<(LogFile, Vec<u8>, PathBuf)> = Vec::new();
    for &member in &p.members {
        let Some(dir) = source.partition_dir(member) else {
            continue;
        };
        let path = dir.join(log_file_name(p.partition_id));
        // A log whose creation was cut short is only its temporary file, which the
        // server renames when it starts if it begins with a whole `Meta` record.
        let read = match read_log_file(&path) {
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                read_log_file(&path.with_extension(TEMPORARY_EXTENSION))
            }
            other => other,
        };
        let read = read.and_then(|(log, bytes)| {
            check_old_file(&path, &log)?;
            Ok((log, bytes))
        });
        match read {
            Ok((log, bytes)) if log.meta == p.meta => found.push((log, bytes, path)),
            Ok(_) => {
                return Err(invalid_data(format!(
                    "partition {} ({}): {} holds another partition's log",
                    p.partition_id,
                    p.meta.name,
                    path.display()
                )));
            }
            Err(err)
                if matches!(
                    err.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::InvalidData
                ) => {}
            Err(err) => return Err(err),
        }
    }
    let highest_promise = found.iter().map(|(log, ..)| log.promise).max().unwrap_or(0);
    if found.len() < majority(p.members.len()) {
        if !ever_appointed && found.iter().all(|(log, ..)| log.len() == 0) {
            let (log, bytes) = new_log_file(&p.meta);
            return Ok(LogCopy {
                log,
                bytes,
                from: None,
                highest_promise,
            });
        }
        return Err(invalid_data(format!(
            "partition {} ({}): logs from {} of its {} members, fewer than a majority",
            p.partition_id,
            p.meta.name,
            found.len(),
            p.members.len()
        )));
    }
    let advanced = |log: &LogFile| (log.last_epoch(), log.len());
    let mut best = 0;
    for (i, (log, ..)) in found.iter().enumerate() {
        if advanced(log) > advanced(&found[best].0) {
            best = i;
        }
    }
    let (log, bytes, path) = found.swap_remove(best);
    Ok(LogCopy {
        log,
        bytes,
        from: Some(path),
        highest_promise,
    })
}

/// Reads the target back: its journal names every target server in every set and
/// member list and records the copies it was given; every block file and log is the
/// one written.
fn verify(
    target: &Layout,
    to: Shape,
    copies: &[(u64, Copy)],
    logs: &[(u64, LogCopy)],
) -> io::Result<()> {
    let fail = |why: String| {
        Err(invalid_data(format!(
            "the target does not read back: {why}"
        )))
    };
    let lookup = LookupService::read_only(&target.lookup)?;
    let blocks = lookup.block_summaries();
    let partitions = lookup.partition_summaries();
    drop(lookup);
    let misfit = misfits(target, to, &blocks, &partitions);
    if !misfit.is_empty() {
        return fail(misfit.join("; "));
    }
    if blocks.len() != copies.len() || partitions.len() != logs.len() {
        return fail("the journal's blocks or partitions".to_string());
    }
    let target_blocks = target.block_ids();
    for (b, (block_id, copy)) in blocks.iter().zip(copies) {
        if b.block_id != *block_id {
            return fail(format!("block {block_id} is missing from the journal"));
        }
        let sealed_now =
            matches!(b.state, BlockState::Sealed { .. }) && matches!(copy, Copy::Sealed { .. });
        let holders: Vec<NodeId> = if sealed_now {
            target_blocks.clone()
        } else {
            Vec::new()
        };
        if b.holders != holders {
            return fail(format!("block {block_id}: holders {:?}", b.holders));
        }
        if let (
            BlockState::Sealed { length, checksum },
            Copy::Sealed {
                length: l,
                checksum: c,
                ..
            },
        ) = (b.state, copy)
            && (length, checksum) != (*l, *c)
        {
            return fail(format!("block {block_id}: the journal's version"));
        }
        for (_, dir) in &target.block_servers {
            match copy {
                Copy::Sealed {
                    length, checksum, ..
                } => {
                    let path = block_files::sealed_path(dir, *block_id);
                    if block_files::check_sealed(&path, *block_id)? != (*length, *checksum) {
                        return fail(format!("{} is another version", path.display()));
                    }
                }
                Copy::Open {
                    group,
                    frozen,
                    incomplete,
                    ids,
                    ..
                } => {
                    let path = block_files::open_path(dir, *block_id);
                    let file = block_files::read_open(&path, *block_id)?;
                    if file.group != *group
                        || file.frozen != *frozen
                        || file.incomplete != *incomplete
                        || ids_of(&file) != *ids
                    {
                        return fail(format!("{} holds other entries", path.display()));
                    }
                }
                Copy::Unwritten => {
                    if block_files::open_path(dir, *block_id).exists() {
                        return fail(format!("block {block_id} was never written"));
                    }
                }
            }
        }
    }
    for (p, (partition_id, copy)) in partitions.iter().zip(logs) {
        if p.partition_id != *partition_id || p.primary.is_some() {
            return fail(format!("partition {partition_id} in the journal"));
        }
        let last: Option<&LogEntry> = copy.log.entries.last();
        for (_, dir) in &target.partition_servers {
            let path = dir.join(log_file_name(*partition_id));
            let (log, _) = read_log_file(&path)?;
            if log != copy.log || log.entries.last() != last {
                return fail(format!(
                    "partition {partition_id}: the log in {}",
                    dir.display()
                ));
            }
            // Every old entry of the copy, read back.
            if let Err(err) = check_old_file(&path, &log) {
                return fail(format!(
                    "partition {partition_id}: the old entries in {}: {err}",
                    dir.display()
                ));
            }
        }
    }
    Ok(())
}

/// Writes `bytes` as a new file at `path`, synced, its name left for the caller to make
/// durable.
fn write_synced(path: &Path, bytes: &[u8]) -> io::Result<()> {
    use std::io::Write;
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)?;
    names::created(path);
    file.write_all(bytes)?;
    file.sync_all()
}

fn invalid_data(why: String) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, why)
}

fn invalid_input(why: String) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, why)
}
