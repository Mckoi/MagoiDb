//! Memory accounting and the partial flush.
//!
//! When the working tree is over the memory budget, nodes are dropped or written
//! until it is down to half the budget: clean nodes first, then dirty leaves, then
//! dirty branches that are legal blocks on their own. The result is not a valid
//! stored tree. Only a full flush produces one.

use std::collections::HashSet;

use crate::block_store::{BlockKey, BlockStore};

use super::BTreeError;
use super::access::Ctx;
use super::edit::{grow_root, split_child};
use super::node::{Branch, Child, ENTRY_BYTES, Entry, encode_branch, merge_holes};

/// Memory the working tree counts as.
pub(crate) fn memory(root: Option<&Child>) -> usize {
    root.map_or(0, Child::mem)
}

/// Brings the working tree down to half the budget if it is over the budget.
///
/// Some nodes cannot be written early, so this can end above its target. `floor` holds
/// where the last call ended, and the next one runs only once memory has grown a
/// quarter of the budget beyond it. A scan any sooner would find little to write, and
/// scanning on every edit would cost time in proportion to the memory that is stuck.
pub(crate) fn relieve<S: BlockStore>(
    ctx: &mut Ctx<'_, S>,
    root: &mut Option<Child>,
    floor: &mut usize,
) -> Result<(), BTreeError> {
    let budget = ctx.config.memory_budget;
    if memory(root.as_ref()) <= budget.max(floor.saturating_add(budget / 4)) {
        return Ok(());
    }
    let target = budget / 2;
    let result = shed(ctx, root, target);
    let used = memory(root.as_ref());
    // After a failed write, try again at the next edit.
    *floor = if result.is_ok() && used > target {
        used
    } else {
        0
    };
    result
}

/// Drops and writes nodes until memory is at most `target`, or nothing more can go.
fn shed<S: BlockStore>(
    ctx: &mut Ctx<'_, S>,
    root: &mut Option<Child>,
    target: usize,
) -> Result<(), BTreeError> {
    drop_clean(root, target);
    if memory(root.as_ref()) <= target {
        return Ok(());
    }
    write_leaves(ctx, root, target)?;
    loop {
        let before = memory(root.as_ref());
        if before <= target {
            return Ok(());
        }
        write_branches(ctx, root, target)?;
        if memory(root.as_ref()) >= before {
            return Ok(());
        }
    }
}

/// A node that could be dropped or written, found by its path from the root.
struct Candidate {
    touched: u64,
    /// Position in a post-order walk, so children come before parents on a tie.
    order: usize,
    path: Vec<usize>,
    /// Memory that dropping or writing it frees, roughly.
    frees: usize,
}

/// Sorts candidates oldest first and keeps the fewest that free `need` bytes.
fn choose(mut candidates: Vec<Candidate>, need: usize) -> Vec<Candidate> {
    candidates.sort_by_key(|c| (c.touched, c.order));
    let mut freed = 0;
    let mut chosen = Vec::new();
    for candidate in candidates {
        if freed >= need {
            break;
        }
        freed += candidate.frees;
        chosen.push(candidate);
    }
    chosen
}

/// Drops clean nodes from memory, least recently used first, until memory is at most
/// `target`. Nothing is written.
pub(crate) fn drop_clean(root: &mut Option<Child>, target: usize) {
    let Some(Child::Branch(branch)) = root.as_ref() else {
        return;
    };
    let mut candidates = Vec::new();
    let mut order = 0;
    collect_clean(branch, &mut Vec::new(), &mut order, &mut candidates);
    if !branch.is_dirty() {
        candidates.push(Candidate {
            touched: branch.touched,
            order,
            path: Vec::new(),
            frees: branch.mem,
        });
    }
    candidates.sort_by_key(|c| (c.touched, c.order));
    for candidate in candidates {
        if memory(root.as_ref()) <= target {
            break;
        }
        match root {
            Some(Child::Branch(branch)) if candidate.path.is_empty() => {
                if let Some(block) = branch.stored {
                    *root = Some(Child::Stored(block));
                }
            }
            Some(Child::Branch(branch)) => drop_at(branch, &candidate.path),
            _ => break,
        }
    }
}

fn collect_clean(
    node: &Branch,
    path: &mut Vec<usize>,
    order: &mut usize,
    out: &mut Vec<Candidate>,
) {
    for (i, entry) in node.entries.iter().enumerate() {
        path.push(i);
        let touched = match &entry.child {
            Child::Branch(branch) => {
                collect_clean(branch, path, order, out);
                branch.stored.map(|_| branch.touched)
            }
            Child::Leaf(leaf) => leaf.stored.map(|_| leaf.touched),
            Child::Stored(_) | Child::Hole => None,
        };
        if let Some(touched) = touched {
            out.push(Candidate {
                touched,
                order: *order,
                path: path.clone(),
                frees: entry.child.mem(),
            });
            *order += 1;
        }
        path.pop();
    }
}

/// Drops the clean node at `path` under `node`, if it is still in memory.
fn drop_at(node: &mut Branch, path: &[usize]) {
    let Some(entry) = node.entries.get_mut(path[0]) else {
        return;
    };
    if path.len() == 1 {
        if !entry.child.is_dirty()
            && let Some(block) = entry.child.block_key()
        {
            entry.child = Child::Stored(block);
        }
    } else if let Child::Branch(branch) = &mut entry.child {
        drop_at(branch, &path[1..]);
    }
    node.refresh_mem();
}

/// Writes dirty leaves, least recently edited first, until memory is at most
/// `target`. A leaf over the leaf cap is written as full leaves and a remainder.
fn write_leaves<S: BlockStore>(
    ctx: &mut Ctx<'_, S>,
    root: &mut Option<Child>,
    target: usize,
) -> Result<(), BTreeError> {
    let Some(Child::Branch(branch)) = root.as_mut() else {
        return Ok(());
    };
    let mut candidates = Vec::new();
    let mut order = 0;
    collect_dirty_leaves(branch, &mut Vec::new(), &mut order, &mut candidates);
    let need = branch.mem.saturating_sub(target);
    let marked: HashSet<Vec<usize>> = choose(candidates, need)
        .into_iter()
        .map(|c| c.path)
        .collect();
    // Every piece of every marked leaf goes to the store together, in the order the
    // walk below takes them back.
    let mut pieces = Vec::new();
    marked_pieces(
        branch,
        &mut Vec::new(),
        &marked,
        ctx.config.max_leaf_size,
        &mut pieces,
    );
    let results = ctx.access.write_many(&pieces);
    let mut results = results.into_iter();
    let mut error = None;
    write_marked_leaves(
        ctx,
        branch,
        &mut Vec::new(),
        &marked,
        &mut results,
        &mut error,
    );
    debug_assert!(results.next().is_none(), "every result was taken");
    grow_root(ctx.config, ctx.clock, root);
    error.map_or(Ok(()), Err)
}

/// The pieces the marked leaves are written as, of at most `cap` bytes each, in the
/// order [`write_marked_leaves`] visits them.
fn marked_pieces<'a>(
    node: &'a Branch,
    path: &mut Vec<usize>,
    marked: &HashSet<Vec<usize>>,
    cap: usize,
    out: &mut Vec<&'a [u8]>,
) {
    for (i, entry) in node.entries.iter().enumerate() {
        path.push(i);
        match &entry.child {
            Child::Branch(branch) if node.level > 0 && branch.is_dirty() => {
                marked_pieces(branch, path, marked, cap, out);
            }
            Child::Leaf(leaf) if node.level == 0 && marked.contains(path) => {
                out.extend(leaf.bytes.chunks(cap));
            }
            _ => {}
        }
        path.pop();
    }
}

fn collect_dirty_leaves(
    node: &Branch,
    path: &mut Vec<usize>,
    order: &mut usize,
    out: &mut Vec<Candidate>,
) {
    for (i, entry) in node.entries.iter().enumerate() {
        path.push(i);
        match &entry.child {
            Child::Branch(branch) if branch.is_dirty() => {
                collect_dirty_leaves(branch, path, order, out)
            }
            Child::Leaf(leaf) if leaf.stored.is_none() => {
                out.push(Candidate {
                    touched: leaf.touched,
                    order: *order,
                    path: path.clone(),
                    frees: leaf.bytes.len(),
                });
                *order += 1;
            }
            _ => {}
        }
        path.pop();
    }
}

/// Puts in place the leaves whose paths are marked, taking each piece's result of
/// the write from `results`. A piece that was written becomes a stored entry. Pieces
/// next to each other that were not stay in memory as one dirty leaf, which is never
/// larger than the leaf they came from. Every branch is kept within the in-memory
/// limit.
fn write_marked_leaves<S: BlockStore>(
    ctx: &mut Ctx<'_, S>,
    node: &mut Branch,
    path: &mut Vec<usize>,
    marked: &HashSet<Vec<usize>>,
    results: &mut impl Iterator<Item = Result<BlockKey, BTreeError>>,
    error: &mut Option<BTreeError>,
) {
    let cap = ctx.config.max_leaf_size;
    let old = std::mem::take(&mut node.entries);
    let count = old.len();
    let mut out = Vec::with_capacity(count);
    for (i, mut entry) in old.into_iter().enumerate() {
        path.push(i);
        if node.level > 0 {
            if let Child::Branch(branch) = &mut entry.child
                && branch.is_dirty()
            {
                write_marked_leaves(ctx, branch, path, marked, results, error);
                entry.sync();
            }
            out.push(entry);
        } else if marked.contains(path) {
            let Child::Leaf(leaf) = entry.child else {
                unreachable!("only dirty leaves are marked")
            };
            let mut unwritten: Vec<u8> = Vec::new();
            for piece in leaf.bytes.chunks(cap) {
                match results.next().expect("a result for every piece") {
                    Ok(block) => {
                        if !unwritten.is_empty() {
                            let bytes = std::mem::take(&mut unwritten);
                            out.push(Entry::dirty_leaf(
                                bytes,
                                entry.key,
                                leaf.touched,
                                leaf.appended,
                            ));
                        }
                        out.push(Entry::stored(block, piece.len() as u64, entry.key));
                    }
                    Err(err) => {
                        error.get_or_insert(err);
                        unwritten.extend_from_slice(piece);
                    }
                }
            }
            // What was not written goes back as a leaf that keeps the mark of the one
            // it came from.
            if !unwritten.is_empty() {
                out.push(Entry::dirty_leaf(
                    unwritten,
                    entry.key,
                    leaf.touched,
                    leaf.appended,
                ));
            }
        } else {
            out.push(entry);
        }
        path.pop();
    }
    if out.len() != count {
        node.settled = false;
    }
    node.entries = out;
    split_children(ctx, node);
}

/// Splits every child over the in-memory limit, then refreshes the node's memory.
fn split_children<S>(ctx: &Ctx<'_, S>, node: &mut Branch) {
    for i in (0..node.entries.len()).rev() {
        split_child(ctx.config, ctx.clock, node, i);
    }
    node.refresh_mem();
}

/// Writes dirty branches, least recently edited first, until memory is at most
/// `target`. Such a branch is not the root and has no dirty child. It is written
/// whole, as the fewest blocks of even size that each hold `MIN` to `MAX` entries, so
/// every block written is legal on its own.
///
/// A branch whose entries cannot be split that way, because it has fewer than `MIN`
/// or more than `MAX` but fewer than `2 * MIN`, is pooled with untouched neighbours
/// until the pool can be, as a flush would, and the pool is written instead. A
/// neighbour that is only stored is read. A branch with no untouched neighbour stays
/// in memory.
///
/// The blocks are first made as *queued* parts, then all written together. A part
/// that was written becomes a stored entry. One that was not stays in memory as a
/// dirty branch, settled, since it is already a legal block.
fn write_branches<S: BlockStore>(
    ctx: &mut Ctx<'_, S>,
    root: &mut Option<Child>,
    target: usize,
) -> Result<(), BTreeError> {
    let Some(Child::Branch(branch)) = root.as_mut() else {
        return Ok(());
    };
    let mut candidates = Vec::new();
    let mut order = 0;
    collect_writable(ctx, branch, &mut Vec::new(), &mut order, &mut candidates);
    let need = branch.mem.saturating_sub(target);
    let marked: HashSet<Vec<usize>> = choose(candidates, need)
        .into_iter()
        .map(|c| c.path)
        .collect();
    let mut error = None;
    write_marked_branches(ctx, branch, &mut Vec::new(), &marked, &mut error);
    let mut parts = Vec::new();
    queued_parts(branch, &mut parts);
    let encoded: Vec<Vec<u8>> = parts
        .iter()
        .map(|entry| match &entry.child {
            Child::Branch(part) => encode_branch(part.level, &part.entries),
            _ => unreachable!("only branches are queued"),
        })
        .collect();
    let blocks: Vec<&[u8]> = encoded.iter().map(Vec::as_slice).collect();
    let results = ctx.access.write_many(&blocks);
    debug_assert_eq!(results.len(), parts.len(), "one result for each block");
    for (entry, result) in parts.into_iter().zip(results) {
        match result {
            Ok(block) => entry.child = Child::Stored(block),
            Err(err) => {
                error.get_or_insert(err);
                entry.child.branch_mut().queued = false;
            }
        }
    }
    refresh_dirty_mem(branch);
    grow_root(ctx.config, ctx.clock, root);
    error.map_or(Ok(()), Err)
}

/// The entries of the queued parts under `node`, in key order.
fn queued_parts<'a>(node: &'a mut Branch, out: &mut Vec<&'a mut Entry>) {
    for entry in &mut node.entries {
        let queued = matches!(&entry.child, Child::Branch(branch) if branch.queued);
        if queued {
            out.push(entry);
        } else if let Child::Branch(branch) = &mut entry.child
            && branch.is_dirty()
        {
            queued_parts(branch, out);
        }
    }
}

/// Recomputes the memory of every dirty branch under and including `node`, children
/// first.
fn refresh_dirty_mem(node: &mut Branch) {
    for entry in &mut node.entries {
        if let Child::Branch(branch) = &mut entry.child
            && branch.is_dirty()
        {
            refresh_dirty_mem(branch);
        }
    }
    node.refresh_mem();
}

fn collect_writable<S>(
    ctx: &Ctx<'_, S>,
    node: &Branch,
    path: &mut Vec<usize>,
    order: &mut usize,
    out: &mut Vec<Candidate>,
) {
    let config = ctx.config;
    for (i, entry) in node.entries.iter().enumerate() {
        let Child::Branch(branch) = &entry.child else {
            continue;
        };
        if !branch.is_dirty() {
            continue;
        }
        path.push(i);
        collect_writable(ctx, branch, path, order, out);
        let untouched = |j: usize| node.entries.get(j).is_some_and(|e| !e.child.is_dirty());
        let alone = config.even_split(branch.entries.len()).is_some();
        let pooled = untouched(i + 1) || (i > 0 && untouched(i - 1));
        let writable = (alone || pooled) && branch.entries.iter().all(|e| !e.child.is_dirty());
        if writable {
            out.push(Candidate {
                touched: branch.touched,
                order: *order,
                path: path.clone(),
                frees: branch
                    .entries
                    .iter()
                    .map(|e| ENTRY_BYTES + e.child.mem())
                    .sum(),
            });
            *order += 1;
        }
        path.pop();
    }
}

/// Queues the branches whose paths are marked, as parts to be written. After a failed
/// read it queues nothing more, but still keeps every branch within the in-memory
/// limit.
fn write_marked_branches<S: BlockStore>(
    ctx: &mut Ctx<'_, S>,
    node: &mut Branch,
    path: &mut Vec<usize>,
    marked: &HashSet<Vec<usize>>,
    error: &mut Option<BTreeError>,
) {
    // Entries a pool takes in from the right are taken out of `old`.
    let mut old: Vec<Option<Entry>> = std::mem::take(&mut node.entries)
        .into_iter()
        .map(Some)
        .collect();
    let mut out = Vec::with_capacity(old.len() + 1);
    for i in 0..old.len() {
        let Some(mut entry) = old[i].take() else {
            continue;
        };
        path.push(i);
        if let Child::Branch(branch) = &mut entry.child
            && branch.is_dirty()
        {
            if !marked.contains(path) {
                write_marked_branches(ctx, branch, path, marked, error);
                entry.sync();
            } else if error.is_none() {
                path.pop();
                write_marked(ctx, entry, &mut old[i + 1..], &mut out, error);
                continue;
            }
        }
        out.push(entry);
        path.pop();
    }
    node.entries = out;
    split_children(ctx, node);
}

/// Queues the marked branch in `entry`, pushing what replaces it onto `out`: on its
/// own if its entries split evenly into legal blocks, and otherwise pooled with
/// untouched neighbours until they do. Right neighbours come from `rest`, the entries
/// after it, and left neighbours from the end of `out`. The right is tried first. A
/// part queued just before counts as untouched, as it would once written.
///
/// Neighbours are legal blocks of at least `MIN` entries, so two are always enough:
/// with them the pool holds over `2 * MIN`.
fn write_marked<S: BlockStore>(
    ctx: &mut Ctx<'_, S>,
    mut entry: Entry,
    rest: &mut [Option<Entry>],
    out: &mut Vec<Entry>,
    error: &mut Option<BTreeError>,
) {
    let Child::Branch(branch) = &mut entry.child else {
        unreachable!("only branches are marked")
    };
    if ctx.config.even_split(branch.entries.len()).is_some() {
        queue_in_parts(ctx, branch, out);
        return;
    }
    let level = branch.level;
    let mut pool = std::mem::take(&mut branch.entries);
    let untouched = |e: &Entry| match &e.child {
        Child::Branch(part) if part.queued => true,
        child => !child.is_dirty(),
    };
    let mut right = 0;
    let mut taken = false;
    loop {
        let side = if rest
            .get(right)
            .and_then(Option::as_ref)
            .is_some_and(untouched)
        {
            Side::Right
        } else if out.last().is_some_and(untouched) {
            Side::Left
        } else {
            break;
        };
        let mut neighbour = match side {
            Side::Right => rest[right].take(),
            Side::Left => out.pop(),
        }
        .expect("the neighbour is there");
        if let Child::Stored(block) = neighbour.child {
            match ctx.access.read_child_branch(block, level, &neighbour) {
                Ok(read) => neighbour.child = Child::Branch(Box::new(read)),
                Err(err) => {
                    *error = Some(err);
                    match side {
                        Side::Right => rest[right] = Some(neighbour),
                        Side::Left => out.push(neighbour),
                    }
                    break;
                }
            }
        }
        let Child::Branch(neighbour) = neighbour.child else {
            unreachable!("an untouched entry above the bottom level is a branch")
        };
        match side {
            Side::Right => {
                pool.extend(neighbour.entries);
                right += 1;
            }
            Side::Left => {
                let mut left = neighbour.entries;
                left.append(&mut pool);
                pool = left;
            }
        }
        taken = true;
        if level == 0 {
            // A record's holes at the end of one bottom branch and the start of the
            // next are now side by side.
            merge_holes(&mut pool);
        }
        if ctx.config.even_split(pool.len()).is_some() {
            let mut pool = Branch::dirty(level, pool, ctx.clock);
            queue_in_parts(ctx, &mut pool, out);
            return;
        }
    }
    // No neighbour left, or a read failed: what was pooled stays in memory unwritten.
    if taken {
        out.push(Entry::branch(Box::new(Branch::dirty(
            level, pool, ctx.clock,
        ))));
    } else {
        branch.entries = pool;
        out.push(entry);
    }
}

#[derive(Clone, Copy)]
enum Side {
    Left,
    Right,
}

/// Takes every entry of a writable branch into the fewest parts of even size, each a
/// legal block queued to be written, and pushes an entry for each onto `out`.
fn queue_in_parts<S>(ctx: &Ctx<'_, S>, branch: &mut Branch, out: &mut Vec<Entry>) {
    let n = branch.entries.len();
    let k = ctx
        .config
        .even_split(n)
        .expect("only branches that split evenly are written early");
    for part in 0..k {
        let len = n / k + usize::from(part < n % k);
        let entries: Vec<Entry> = branch.entries.drain(..len).collect();
        let mut part = Branch::dirty(branch.level, entries, ctx.clock);
        part.settled = true;
        part.queued = true;
        out.push(Entry::branch(Box::new(part)));
    }
}
