//! Edits to the working tree. Every public edit is one or more splices: at an
//! absolute position, remove some bytes of one record and put something in their
//! place.
//!
//! A splice has two phases. The load phase reads from the store every node the edit
//! will change and keeps it in memory, unchanged. The apply phase then changes memory
//! only and cannot fail, so a failed read leaves the working tree as it was.

use std::ops::Range;

use crate::block_store::BlockStore;

use super::access::Ctx;
use super::node::{Branch, Child, Entry, Graft, Leaf, merge_holes};
use super::{BTreeConfig, BTreeError};

/// What a splice puts in place of the bytes it removes.
pub(crate) enum Insert<'a> {
    Nothing,
    Bytes(&'a [u8]),
    Hole(u64),
    /// Leaves and holes of another version, taken as they are: no leaf is read or
    /// written. Only inserted where the record has no entry the position falls
    /// inside, so they always go beside the entries there.
    Entries(&'a [Graft]),
    /// Bytes added at the record's end by an append. They join the record's last
    /// entry only if it is a dirty leaf, and otherwise go beside it as new leaves
    /// marked [`appended`](super::node::Leaf::appended), so no leaf is read.
    Append(&'a [u8]),
}

pub(crate) struct Splice<'a> {
    /// The record being edited.
    pub(crate) key: u128,
    /// Whether the byte before `pos` belongs to the record, so that new bytes join the
    /// record's own entries. A wrong answer sends the load phase down a path the apply
    /// phase does not take, which then panics on a node it did not load.
    pub(crate) joins_record: bool,
    /// Absolute position of the edit.
    pub(crate) pos: u64,
    /// Bytes removed from `pos` onward.
    pub(crate) del: u64,
    pub(crate) ins: Insert<'a>,
}

impl Splice<'_> {
    fn removes(&self) -> Range<u64> {
        self.pos..self.pos + self.del
    }

    fn inserts(&self) -> bool {
        !matches!(self.ins, Insert::Nothing)
    }
}

/// Applies one splice to the working tree.
pub(crate) fn splice<S: BlockStore>(
    ctx: &mut Ctx<'_, S>,
    root: &mut Option<Child>,
    sp: &Splice<'_>,
) -> Result<(), BTreeError> {
    // Load phase.
    if let Some(child) = root.as_mut() {
        if let Child::Stored(block) = *child {
            let mut branch = ctx.access.read_branch(block)?;
            branch.touched = ctx.clock;
            *child = Child::Branch(Box::new(branch));
        }
        let Child::Branch(branch) = child else {
            return Err(BTreeError::Corrupt("the root is not a branch"));
        };
        let target = insert_target(sp, branch.size());
        prepare(ctx, branch, 0, sp, target)?;
    }

    // Apply phase: memory only.
    let (config, clock) = (ctx.config, ctx.clock);
    if sp.del > 0 {
        let branch = root_branch(root);
        remove(clock, branch, 0, sp.removes());
        if branch.entries.is_empty() {
            *root = None;
        }
    }
    if sp.inserts() {
        match root {
            None => {
                let entries = new_content(config, clock, sp.key, &sp.ins);
                *root = Some(Child::Branch(Box::new(Branch::dirty(0, entries, clock))));
            }
            Some(_) => insert(config, clock, root_branch(root), 0, sp),
        }
        grow_root(config, clock, root);
    }
    Ok(())
}

fn root_branch(root: &mut Option<Child>) -> &mut Branch {
    match root {
        Some(Child::Branch(branch)) => branch,
        _ => panic!("an edit reached a root that was not loaded"),
    }
}

/// The byte, in positions from before the removal, whose path the insert walk will
/// take. `None` when nothing is inserted or the tree is empty once the removal is
/// done.
///
/// The insert walk keeps to the byte before the position when that byte belongs to
/// the record, so new bytes join the record's own leaves. Otherwise it takes the
/// byte after the position, and failing that the last byte of the tree.
fn insert_target(sp: &Splice<'_>, total: u64) -> Option<u64> {
    if !sp.inserts() {
        None
    } else if sp.joins_record {
        Some(sp.pos - 1)
    } else if sp.pos + sp.del < total {
        Some(sp.pos + sp.del)
    } else if sp.pos > 0 {
        Some(sp.pos - 1)
    } else {
        None
    }
}

/// Loads into memory every child of `node` that the splice changes: those partly
/// inside the removed range, and those on the insert walk's path.
fn prepare<S: BlockStore>(
    ctx: &mut Ctx<'_, S>,
    node: &mut Branch,
    node_start: u64,
    sp: &Splice<'_>,
    target: Option<u64>,
) -> Result<(), BTreeError> {
    let level = node.level;
    let removes = sp.removes();
    let mut result = Ok(());
    let mut start = node_start;
    for entry in &mut node.entries {
        let end = start + entry.size;
        let overlaps = start < removes.end && end > removes.start;
        let partly = overlaps && !(start >= removes.start && end <= removes.end);
        let on_path = target.is_some_and(|t| start <= t && t < end);
        if level > 0 {
            if partly || on_path {
                result = load_branch(ctx, entry, level - 1)
                    .and_then(|()| prepare(ctx, entry.child.branch_mut(), start, sp, target));
            }
        } else if partly || (on_path && insert_changes_leaf(ctx.config, entry, start, end, sp)) {
            result = load_leaf(ctx, entry);
        }
        if result.is_err() {
            break;
        }
        start = end;
    }
    node.refresh_mem();
    result
}

/// Whether the insert walk, ending at this entry, adds to the leaf itself rather than
/// putting new content beside it. Only called for an entry outside the removed range.
/// Grafts and appends never need a leaf read: an append joins only a dirty leaf,
/// which is in memory already.
fn insert_changes_leaf(
    config: &BTreeConfig,
    entry: &Entry,
    start: u64,
    end: u64,
    sp: &Splice<'_>,
) -> bool {
    if entry.key != sp.key
        || entry.is_hole()
        || matches!(sp.ins, Insert::Entries(_) | Insert::Append(_))
    {
        return false;
    }
    let inside = start < sp.pos && sp.pos < end;
    inside || (matches!(sp.ins, Insert::Bytes(_)) && entry.size < config.max_leaf_size as u64)
}

fn load_branch<S: BlockStore>(
    ctx: &Ctx<'_, S>,
    entry: &mut Entry,
    level: u8,
) -> Result<(), BTreeError> {
    if let Child::Stored(block) = entry.child {
        let mut branch = ctx.access.read_child_branch(block, level, entry)?;
        branch.touched = ctx.clock;
        entry.child = Child::Branch(Box::new(branch));
    }
    Ok(())
}

fn load_leaf<S: BlockStore>(ctx: &Ctx<'_, S>, entry: &mut Entry) -> Result<(), BTreeError> {
    if let Child::Stored(block) = entry.child {
        let bytes = ctx.access.read_leaf(block, entry.size)?;
        entry.child = Child::Leaf(Box::new(Leaf {
            bytes,
            stored: Some(block),
            touched: ctx.clock,
            appended: false,
        }));
    }
    Ok(())
}

/// Removes the bytes at absolute positions `range` from under `node`. Children wholly
/// inside the range are dropped without being visited.
fn remove(clock: u64, node: &mut Branch, node_start: u64, range: Range<u64>) {
    let old = std::mem::take(&mut node.entries);
    let mut kept = Vec::with_capacity(old.len());
    let mut start = node_start;
    for mut entry in old {
        let entry_start = start;
        let end = start + entry.size;
        start = end;
        if end <= range.start || entry_start >= range.end {
            kept.push(entry);
            continue;
        }
        if entry_start >= range.start && end <= range.end {
            continue;
        }
        let a = range.start.max(entry_start) - entry_start;
        let z = range.end.min(end) - entry_start;
        match &mut entry.child {
            Child::Branch(branch) => {
                remove(clock, branch, entry_start, range.clone());
                if branch.entries.is_empty() {
                    continue;
                }
            }
            Child::Leaf(leaf) => {
                leaf.bytes.drain(a as usize..z as usize);
                leaf.stored = None;
                leaf.touched = clock;
            }
            Child::Hole => entry.size -= z - a,
            Child::Stored(_) => panic!("an edit reached a node that was not loaded"),
        }
        entry.sync();
        kept.push(entry);
    }
    node.entries = kept;
    if node.level == 0 {
        merge_holes(&mut node.entries);
    }
    node.mark_dirty(clock);
    node.refresh_mem();
}

/// Inserts the splice's content at absolute position `sp.pos` under `node`.
fn insert(config: &BTreeConfig, clock: u64, node: &mut Branch, node_start: u64, sp: &Splice<'_>) {
    let (i, offset) = choose(node, node_start, sp.pos, sp.key);
    if node.level > 0 {
        let entry = &mut node.entries[i];
        let Child::Branch(child) = &mut entry.child else {
            panic!("an edit reached a branch that was not loaded");
        };
        insert(config, clock, child, sp.pos - offset, sp);
        entry.sync();
        split_child(config, clock, node, i);
    } else {
        insert_bottom(config, clock, node, i, offset, sp);
        merge_holes(&mut node.entries);
    }
    node.mark_dirty(clock);
    node.refresh_mem();
}

/// Picks the entry the insert walk steps into, and the offset within it: the first
/// entry whose range reaches `pos`, unless `pos` is at its end, its key is below the
/// record's and there is a next entry. Then the next entry, at offset 0.
fn choose(node: &Branch, node_start: u64, pos: u64, key: u128) -> (usize, u64) {
    let count = node.entries.len();
    let mut start = node_start;
    for (i, entry) in node.entries.iter().enumerate() {
        let end = start + entry.size;
        if end >= pos {
            if end == pos && entry.key < key && i + 1 < count {
                return (i + 1, 0);
            }
            return (i, pos - start);
        }
        start = end;
    }
    panic!("an insert position past the end of a branch");
}

/// Inserts at `offset` within entry `i` of a bottom branch.
fn insert_bottom(
    config: &BTreeConfig,
    clock: u64,
    node: &mut Branch,
    i: usize,
    offset: u64,
    sp: &Splice<'_>,
) {
    let cap = config.max_leaf_size;
    let key = sp.key;
    let beside = if offset == 0 { i..i } else { i + 1..i + 1 };
    let entry = &mut node.entries[i];
    let size = entry.size;
    let inside = offset > 0 && offset < size;
    debug_assert!(
        !matches!(sp.ins, Insert::Append(_)) || entry.key != key || offset == size,
        "an append that is not at its record's end"
    );
    if let Insert::Entries(grafts) = sp.ins {
        debug_assert!(entry.key != key || !inside, "a graft inside an entry");
        node.entries
            .splice(beside, grafts.iter().map(|g| g.entry(key)));
        return;
    }
    let (range, new) = if entry.key != key {
        // The record has nothing here yet: the content stands alone.
        (beside, new_content(config, clock, key, &sp.ins))
    } else {
        match (&mut entry.child, &sp.ins) {
            (Child::Hole, Insert::Hole(n)) => {
                entry.size += n;
                return;
            }
            (Child::Hole, Insert::Bytes(bytes)) => {
                let mut new = Vec::new();
                if offset > 0 {
                    new.push(Entry::hole(offset, key));
                }
                new.extend(leaf_entries(cap, clock, key, bytes.to_vec(), false));
                if offset < size {
                    new.push(Entry::hole(size - offset, key));
                }
                (i..i + 1, new)
            }
            // An append joins a dirty last leaf, which costs no read. The leaf keeps
            // its own mark: one an ordinary edit made dirty is no pure append anyway.
            (Child::Leaf(leaf), Insert::Append(bytes)) if leaf.stored.is_none() => {
                leaf.bytes.extend_from_slice(bytes);
                leaf.touched = clock;
                if leaf.bytes.len() <= 2 * cap {
                    entry.sync();
                    return;
                }
                let appended = leaf.appended;
                let bytes = std::mem::take(&mut leaf.bytes);
                (i..i + 1, leaf_entries(cap, clock, key, bytes, appended))
            }
            // Bytes join a leaf that is below the cap, or that is already a dirty
            // buffer, which costs no read. Appends then leave every buffer but the
            // last one full.
            (Child::Leaf(leaf), Insert::Bytes(bytes))
                if inside || leaf.bytes.len() < cap || leaf.stored.is_none() =>
            {
                let at = offset as usize;
                leaf.bytes.splice(at..at, bytes.iter().copied());
                leaf.stored = None;
                leaf.touched = clock;
                if leaf.bytes.len() <= 2 * cap {
                    entry.sync();
                    return;
                }
                let appended = leaf.appended;
                let bytes = std::mem::take(&mut leaf.bytes);
                (i..i + 1, leaf_entries(cap, clock, key, bytes, appended))
            }
            (Child::Leaf(leaf), Insert::Hole(n)) if inside => {
                let tail = leaf.bytes.split_off(offset as usize);
                leaf.stored = None;
                leaf.touched = clock;
                entry.sync();
                (
                    i + 1..i + 1,
                    vec![Entry::hole(*n, key), Entry::leaf(tail, key, clock)],
                )
            }
            (Child::Stored(_), Insert::Bytes(_)) if inside || size < cap as u64 => {
                panic!("an edit reached a leaf that was not loaded")
            }
            (Child::Stored(_), Insert::Hole(_)) if inside => {
                panic!("an edit reached a leaf that was not loaded")
            }
            // At the edge of a leaf that stays as it is, a hole, or a leaf an append
            // does not join: the content goes beside it.
            _ => (beside, new_content(config, clock, key, &sp.ins)),
        }
    };
    node.entries.splice(range, new);
}

/// Entries holding new content for record `key`.
fn new_content(config: &BTreeConfig, clock: u64, key: u128, ins: &Insert<'_>) -> Vec<Entry> {
    let cap = config.max_leaf_size;
    match ins {
        Insert::Nothing => Vec::new(),
        Insert::Bytes(bytes) => leaf_entries(cap, clock, key, bytes.to_vec(), false),
        Insert::Append(bytes) => leaf_entries(cap, clock, key, bytes.to_vec(), true),
        Insert::Hole(n) => vec![Entry::hole(*n, key)],
        Insert::Entries(grafts) => grafts.iter().map(|g| g.entry(key)).collect(),
    }
}

/// Dirty leaves holding `bytes`, marked `appended` or not. A buffer over twice the
/// leaf cap is cut into full buffers with the remainder last.
fn leaf_entries(cap: usize, clock: u64, key: u128, bytes: Vec<u8>, appended: bool) -> Vec<Entry> {
    if bytes.len() <= 2 * cap {
        return vec![Entry::dirty_leaf(bytes, key, clock, appended)];
    }
    bytes
        .chunks(cap)
        .map(|chunk| Entry::dirty_leaf(chunk.to_vec(), key, clock, appended))
        .collect()
}

/// If child `i` of `parent` is a branch over the in-memory limit of `2 * MAX`
/// entries, spreads its entries evenly over the fewest branches that hold them. Each
/// then holds `MIN` to `MAX` entries, so each is a legal block that a partial flush
/// can write once its children are stored. The child keeps the last part, and new
/// branches for the others go before it. Returns how many were added.
pub(crate) fn split_child(
    config: &BTreeConfig,
    clock: u64,
    parent: &mut Branch,
    i: usize,
) -> usize {
    let Child::Branch(child) = &mut parent.entries[i].child else {
        return 0;
    };
    let n = child.entries.len();
    if n <= 2 * config.max_branch_entries {
        return 0;
    }
    let k = config
        .even_split(n)
        .expect("over 2 * MAX entries, which is at least 2 * MIN, split evenly");
    // The parts are n / k entries, one more for the first n % k, so the last part,
    // which the child keeps, has n / k.
    let level = child.level;
    let rest = child.entries.split_off(n - n / k);
    let front = std::mem::replace(&mut child.entries, rest);
    child.mark_dirty(clock);
    child.refresh_mem();
    parent.entries[i].sync();
    let mut front = front.into_iter();
    let new: Vec<Entry> = (0..k - 1)
        .map(|part| {
            let len = n / k + usize::from(part < n % k);
            let chunk: Vec<Entry> = front.by_ref().take(len).collect();
            Entry::branch(Box::new(Branch::dirty(level, chunk, clock)))
        })
        .collect();
    let added = new.len();
    parent.entries.splice(i..i, new);
    added
}

/// While the root is over its in-memory limit, adds a new root above it and splits
/// the old one.
pub(crate) fn grow_root(config: &BTreeConfig, clock: u64, root: &mut Option<Child>) {
    let limit = config.root_memory_limit();
    while let Some(Child::Branch(old)) =
        root.take_if(|c| matches!(c, Child::Branch(b) if b.entries.len() > limit))
    {
        let level = old.level.checked_add(1).expect("the tree is too tall");
        let mut new_root = Branch::dirty(level, vec![Entry::branch(old)], clock);
        split_child(config, clock, &mut new_root, 0);
        new_root.refresh_mem();
        *root = Some(Child::Branch(Box::new(new_root)));
    }
}
