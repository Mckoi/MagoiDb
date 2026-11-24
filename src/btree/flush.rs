//! Flush: turns the working tree into a legal stored tree.
//!
//! The plan phase settles every dirty node: it tidies leaves and holes, and spreads
//! branch entries between neighbours until every branch is within its limits. It
//! reads neighbours when it needs them but writes nothing. The write phase then
//! writes every dirty node in one linked call, leaves first and then each level of
//! branches, each branch linking to its dirty children.

use crate::block_store::{BlockKey, BlockStore, Link, LinkedBlock};

use super::BTreeError;
use super::access::Ctx;
use super::edit::{grow_root, split_child};
use super::node::{Branch, Child, Entry, Leaf, encode_branch_linking, merge_holes};

/// Flushes the working tree and returns its new root.
pub(crate) fn flush<S: BlockStore>(
    ctx: &mut Ctx<'_, S>,
    root: &mut Option<Child>,
) -> Result<Option<BlockKey>, BTreeError> {
    plan(ctx, root)?;
    if let Some(child) = root.as_mut() {
        write(ctx, child)?;
    }
    Ok(root
        .as_ref()
        .map(|child| child.block_key().expect("a written root has a block")))
}

/// The plan phase. On failure the working tree holds the same contents, within the
/// relaxed limits.
fn plan<S: BlockStore>(ctx: &mut Ctx<'_, S>, root: &mut Option<Child>) -> Result<(), BTreeError> {
    let Some(Child::Branch(branch)) = root.as_mut() else {
        return Ok(());
    };
    if !branch.is_dirty() {
        return Ok(());
    }
    let level = branch.level;
    let result = settle(ctx, &mut branch.entries, level);
    branch.refresh_mem();
    if let Err(err) = result {
        repair(ctx, branch);
        grow_root(ctx.config, ctx.clock, root);
        return Err(err);
    }
    apply_root_rules(ctx, root);
    Ok(())
}

/// Settles `list`, the entries of a branch at `level`, or a pool of such entries.
///
/// Afterwards every child in the list is settled, or the list is a single unsettled
/// node that could not be made legal without neighbours from outside the list. That
/// node is carried up: the caller settles it once it has neighbours.
fn settle<S: BlockStore>(
    ctx: &mut Ctx<'_, S>,
    list: &mut Vec<Entry>,
    level: u8,
) -> Result<(), BTreeError> {
    if level == 0 {
        return tidy(ctx, list);
    }
    let mut i = 0;
    while i < list.len() {
        if list[i].child.is_settled() {
            i += 1;
            continue;
        }
        let mut j = i + 1;
        while j < list.len() && !list[j].child.is_settled() {
            j += 1;
        }
        // Settle each child's own entries first. At level 1 the children's entries
        // are leaves, and tidying the pool below covers them.
        if level >= 2 {
            for entry in &mut list[i..j] {
                let branch = entry.child.branch_mut();
                let result = settle(ctx, &mut branch.entries, level - 1);
                branch.refresh_mem();
                entry.sync();
                result?;
            }
        }
        i = settle_run(ctx, list, i, j, level)?;
    }
    Ok(())
}

/// Settles the run of unsettled children `list[i..j]`. Returns the index after the
/// nodes that replace the run.
fn settle_run<S: BlockStore>(
    ctx: &mut Ctx<'_, S>,
    list: &mut Vec<Entry>,
    i: usize,
    j: usize,
    level: u8,
) -> Result<usize, BTreeError> {
    let child_level = level - 1;
    let mut pool: Vec<Entry> = Vec::new();
    for entry in list.drain(i..j) {
        pool.append(&mut into_branch(entry).entries);
    }
    // The run now sits between list[..lo] and list[lo..].
    let mut lo = i;
    loop {
        if let Err(err) = settle(ctx, &mut pool, child_level) {
            restore(ctx, list, lo, pool, child_level);
            return Err(err);
        }
        if pool.is_empty() {
            return Ok(lo);
        }
        if let Some(k) = ctx.config.even_split(pool.len()) {
            let nodes = spread(ctx.clock, pool, k, child_level);
            let added = nodes.len();
            list.splice(lo..lo, nodes);
            return Ok(lo + added);
        }
        // Too few entries, or too many for one node and too few for two: take in a
        // neighbour, on the right if there is one.
        let side = if lo < list.len() {
            lo
        } else if lo > 0 {
            lo - 1
        } else {
            // Nothing left in this list: carry the pool up as one unsettled node.
            let node = Branch::dirty(child_level, pool, ctx.clock);
            list.insert(lo, Entry::branch(Box::new(node)));
            return Ok(lo + 1);
        };
        match take_neighbour(ctx, list, side, child_level) {
            Ok(mut entries) if side == lo => pool.append(&mut entries),
            Ok(mut entries) => {
                lo -= 1;
                entries.append(&mut pool);
                pool = entries;
            }
            Err(err) => {
                restore(ctx, list, lo, pool, child_level);
                return Err(err);
            }
        }
    }
}

/// Removes `list[index]` and returns its entries, reading it first if it is stored.
fn take_neighbour<S: BlockStore>(
    ctx: &Ctx<'_, S>,
    list: &mut Vec<Entry>,
    index: usize,
    level: u8,
) -> Result<Vec<Entry>, BTreeError> {
    let entry = &mut list[index];
    if let Child::Stored(block) = entry.child {
        let branch = ctx.access.read_child_branch(block, level, entry)?;
        entry.child = Child::Branch(Box::new(branch));
    }
    Ok(into_branch(list.remove(index)).entries)
}

fn into_branch(entry: Entry) -> Branch {
    match entry.child {
        Child::Branch(branch) => *branch,
        _ => panic!("expected a branch in memory"),
    }
}

/// Puts a pool back into `list` at `at` after a failure, as unsettled nodes within
/// the in-memory limit, so the working tree keeps its contents.
fn restore<S>(ctx: &Ctx<'_, S>, list: &mut Vec<Entry>, at: usize, pool: Vec<Entry>, level: u8) {
    let chunk = 2 * ctx.config.max_branch_entries;
    let mut nodes = Vec::new();
    let mut pool = pool.into_iter();
    loop {
        let part: Vec<Entry> = pool.by_ref().take(chunk).collect();
        if part.is_empty() {
            break;
        }
        nodes.push(Entry::branch(Box::new(Branch::dirty(
            level, part, ctx.clock,
        ))));
    }
    list.splice(at..at, nodes);
}

/// Spreads `pool` evenly over `k` new settled nodes at `level`.
fn spread(clock: u64, pool: Vec<Entry>, k: usize, level: u8) -> Vec<Entry> {
    let base = pool.len() / k;
    let extra = pool.len() % k;
    let mut pool = pool.into_iter();
    (0..k)
        .map(|n| {
            let part: Vec<Entry> = pool.by_ref().take(base + usize::from(n < extra)).collect();
            let mut branch = Branch::dirty(level, part, clock);
            branch.settled = true;
            Entry::branch(Box::new(branch))
        })
        .collect()
}

/// After a failed plan, splits any in-memory branch that a restored pool left over
/// the in-memory limit.
fn repair<S>(ctx: &Ctx<'_, S>, node: &mut Branch) {
    let mut i = 0;
    while i < node.entries.len() {
        if let Child::Branch(child) = &mut node.entries[i].child
            && child.is_dirty()
        {
            repair(ctx, child);
            node.entries[i].sync();
            i += split_child(ctx.config, ctx.clock, node, i);
        }
        i += 1;
    }
    node.refresh_mem();
}

/// Tidies the leaves and holes of a bottom-level list.
fn tidy<S: BlockStore>(ctx: &mut Ctx<'_, S>, list: &mut Vec<Entry>) -> Result<(), BTreeError> {
    let config = ctx.config;
    let clock = ctx.clock;
    let cap = config.max_leaf_size;

    // 1. Holes next to holes of the same record are combined.
    merge_holes(list);

    // 2. A short hole next to a dirty buffer becomes zero bytes, unless it lies just
    // before an appended leaf: then it is one of the entries the append left alone.
    let cutoff = config.small_hole_cutoff as u64;
    for i in 0..list.len() {
        let entry = &list[i];
        if !entry.is_hole() || entry.size >= cutoff {
            continue;
        }
        let (key, size) = (entry.key, entry.size as usize);
        let next = list.get(i + 1).filter(|e| e.key == key);
        if next.is_some_and(Entry::is_appended_leaf) {
            continue;
        }
        let near_dirty = (i > 0 && is_dirty_leaf_of(&list[i - 1], key))
            || next.is_some_and(|e| is_dirty_leaf_of(e, key));
        if near_dirty {
            list[i] = Entry::leaf(vec![0; size], key, clock);
        }
    }

    // 3. Dirty buffers next to each other are joined and cut again, full leaves first.
    // The leaves cut from a run are appended if its first leaf is: a run that starts
    // with an appended leaf starts at or after where its record ended.
    let old = std::mem::take(list);
    let mut run: Option<Run> = None;
    for entry in old {
        match entry.child {
            Child::Leaf(leaf) if leaf.stored.is_none() => {
                let leaf = *leaf;
                match &mut run {
                    Some(run) if run.key == entry.key => {
                        run.bytes.extend_from_slice(&leaf.bytes);
                        run.touched = run.touched.max(leaf.touched);
                    }
                    _ => {
                        end_run(&mut run, list, cap);
                        run = Some(Run {
                            key: entry.key,
                            bytes: leaf.bytes,
                            touched: leaf.touched,
                            appended: leaf.appended,
                        });
                    }
                }
            }
            child => {
                end_run(&mut run, list, cap);
                list.push(Entry {
                    child,
                    size: entry.size,
                    key: entry.key,
                });
            }
        }
    }
    end_run(&mut run, list, cap);

    // 4. A dirty leaf below the merge threshold merges into an untouched neighbour of
    // the same record when the two fit in one leaf: left first, then right. An
    // appended leaf never merges into the leaf before it, which the append left alone.
    let threshold = config.leaf_merge_threshold as u64;
    let mut i = 0;
    while i < list.len() {
        if is_dirty_leaf_of(&list[i], list[i].key) && list[i].size < threshold {
            if i > 0 && !list[i].is_appended_leaf() && can_merge(&list[i - 1], &list[i], cap) {
                let mut bytes = clean_leaf_bytes(ctx, &list[i - 1])?;
                let entry = list.remove(i);
                bytes.extend_from_slice(dirty_leaf_bytes(&entry));
                i -= 1;
                list[i] = Entry::leaf(bytes, entry.key, clock);
            }
            if list[i].size < threshold
                && i + 1 < list.len()
                && can_merge(&list[i + 1], &list[i], cap)
            {
                let right = clean_leaf_bytes(ctx, &list[i + 1])?;
                list.remove(i + 1);
                if let Child::Leaf(leaf) = &mut list[i].child {
                    leaf.bytes.extend_from_slice(&right);
                }
                list[i].sync();
            }
        }
        i += 1;
    }
    Ok(())
}

/// Dirty bytes of one record joined from neighbouring leaves, while tidy step 3 runs.
struct Run {
    key: u128,
    bytes: Vec<u8>,
    touched: u64,
    /// Whether the run's first leaf was appended.
    appended: bool,
}

/// Ends a run of joined dirty bytes, cutting it into leaves with full ones first.
fn end_run(run: &mut Option<Run>, list: &mut Vec<Entry>, cap: usize) {
    let Some(Run {
        key,
        bytes,
        touched,
        appended,
    }) = run.take()
    else {
        return;
    };
    if bytes.len() <= cap {
        list.push(Entry::dirty_leaf(bytes, key, touched, appended));
    } else {
        list.extend(
            bytes
                .chunks(cap)
                .map(|c| Entry::dirty_leaf(c.to_vec(), key, touched, appended)),
        );
    }
}

fn is_dirty_leaf_of(entry: &Entry, key: u128) -> bool {
    entry.key == key && matches!(&entry.child, Child::Leaf(leaf) if leaf.stored.is_none())
}

/// Whether `leaf` can merge into `neighbour`: an untouched leaf of the same record
/// that the two fit in.
fn can_merge(neighbour: &Entry, leaf: &Entry, cap: usize) -> bool {
    let untouched = match &neighbour.child {
        Child::Stored(_) => true,
        Child::Leaf(l) => l.stored.is_some(),
        _ => false,
    };
    untouched && neighbour.key == leaf.key && neighbour.size + leaf.size <= cap as u64
}

fn clean_leaf_bytes<S: BlockStore>(ctx: &Ctx<'_, S>, entry: &Entry) -> Result<Vec<u8>, BTreeError> {
    match &entry.child {
        Child::Stored(block) => ctx.access.read_leaf(*block, entry.size),
        Child::Leaf(leaf) => Ok(leaf.bytes.clone()),
        _ => panic!("expected a leaf"),
    }
}

fn dirty_leaf_bytes(entry: &Entry) -> &[u8] {
    match &entry.child {
        Child::Leaf(leaf) => &leaf.bytes,
        _ => panic!("expected a leaf in memory"),
    }
}

/// The rules for the root, once its entries are settled.
fn apply_root_rules<S>(ctx: &Ctx<'_, S>, root: &mut Option<Child>) {
    let config = ctx.config;
    loop {
        let Some(Child::Branch(branch)) = root.as_mut() else {
            return;
        };
        if branch.entries.is_empty() {
            *root = None;
            return;
        }
        if branch.entries.len() == 1 && branch.level > 0 {
            let level = branch.level - 1;
            let only = branch.entries.pop().expect("one entry");
            *root = Some(match only.child {
                // Carried up: its entries become the root's own, one level lower.
                Child::Branch(child) if !child.settled && child.is_dirty() => {
                    Child::Branch(Box::new(Branch::dirty(level, child.entries, ctx.clock)))
                }
                // A settled child becomes the root.
                child => child,
            });
            continue;
        }
        if branch.entries.len() > config.max_root_entries {
            // Over ROOT_MAX, which is at least 2 * MIN, the entries always split evenly.
            let k = config
                .even_split(branch.entries.len())
                .expect("over the root cap, the entries split evenly");
            let level = branch.level;
            let nodes = spread(ctx.clock, std::mem::take(&mut branch.entries), k, level);
            let up = level.checked_add(1).expect("the tree is too tall");
            *root = Some(Child::Branch(Box::new(Branch::dirty(up, nodes, ctx.clock))));
            continue;
        }
        return;
    }
}

/// The write phase: writes every dirty node under and including `child` in one
/// [`BlockStore::write_linked`] call. First every dirty leaf, then the dirty branches
/// of each level from the bottom up, each branch linking to its dirty children, whose
/// keys the store writes in. A store that chooses keys before it sends sends the whole
/// flush at once; the default writes it a level at a time.
///
/// A node is recorded as clean as soon as its write succeeds, even after another
/// write failed, so a retried flush writes nothing twice. A branch whose child failed
/// is not written.
fn write<S: BlockStore>(ctx: &mut Ctx<'_, S>, child: &mut Child) -> Result<(), BTreeError> {
    // The leaves' bytes are lent to the call, and given back below.
    let mut blocks = Vec::new();
    let mut leaves = Vec::new();
    dirty_leaves(child, &mut leaves);
    for leaf in leaves {
        debug_assert!(leaf.bytes.len() <= ctx.config.max_leaf_size);
        blocks.push(LinkedBlock {
            bytes: std::mem::take(&mut leaf.bytes),
            links: Vec::new(),
        });
    }
    // A level's dirty children are the dirty nodes of the level below, in the same
    // order, so each child's index is the next one of that level.
    if let Child::Branch(top) = child {
        let mut below = 0;
        for level in 0..=top.level {
            let first = blocks.len();
            let mut branches = Vec::new();
            dirty_branches_at(top, level, &mut branches);
            for branch in branches {
                let (bytes, unstored) = encode_branch_linking(branch.level, &branch.entries);
                let links = unstored
                    .into_iter()
                    .map(|at| {
                        below += 1;
                        Link { at, to: below - 1 }
                    })
                    .collect();
                blocks.push(LinkedBlock { bytes, links });
            }
            debug_assert_eq!(below, first, "every dirty node has a dirty parent");
            below = first;
        }
    }

    let results = ctx.access.write_linked(&mut blocks);
    debug_assert_eq!(results.len(), blocks.len(), "one result for each block");
    let mut results = results.into_iter();
    let mut blocks = blocks.into_iter();
    let mut failure = None;
    let mut leaves = Vec::new();
    dirty_leaves(child, &mut leaves);
    for leaf in leaves {
        leaf.bytes = blocks.next().expect("a block for each leaf").bytes;
        match results.next().expect("a result for each leaf") {
            Ok(block) => {
                leaf.stored = Some(block);
                leaf.touched = ctx.clock;
                leaf.appended = false;
            }
            Err(err) => {
                failure.get_or_insert(err);
            }
        }
    }
    if let Child::Branch(top) = child {
        for level in 0..=top.level {
            let mut branches = Vec::new();
            dirty_branches_at(top, level, &mut branches);
            for branch in branches {
                match results.next().expect("a result for each branch") {
                    Ok(block) => {
                        branch.stored = Some(block);
                        branch.settled = true;
                        branch.touched = ctx.clock;
                    }
                    Err(err) => {
                        failure.get_or_insert(err);
                    }
                }
            }
        }
    }
    match failure {
        Some(err) => Err(err),
        None => Ok(()),
    }
}

/// The dirty leaves under and including `child`, in key order.
fn dirty_leaves<'a>(child: &'a mut Child, out: &mut Vec<&'a mut Leaf>) {
    match child {
        Child::Leaf(leaf) if leaf.stored.is_none() => out.push(leaf),
        Child::Branch(branch) if branch.stored.is_none() => {
            for entry in &mut branch.entries {
                dirty_leaves(&mut entry.child, out);
            }
        }
        _ => {}
    }
}

/// The dirty branches at `level` under and including `branch`, in key order.
fn dirty_branches_at<'a>(branch: &'a mut Branch, level: u8, out: &mut Vec<&'a mut Branch>) {
    if branch.stored.is_some() || branch.level < level {
        return;
    }
    if branch.level == level {
        out.push(branch);
        return;
    }
    for entry in &mut branch.entries {
        if let Child::Branch(child) = &mut entry.child {
            dirty_branches_at(child, level, out);
        }
    }
}
