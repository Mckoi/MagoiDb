//! One table read in place of the read of one index (`docs/sql-new-reads-plan.md`, sections
//! 11 and 12): through several indexes, an `OR`'s arms each through the best index of its own
//! conjuncts, their ids joined, the `OR` left in the filter whole, or an `AND`'s conjuncts
//! through more than one index, their ids met, what each part answers leaving the filter; or
//! past an index's first column, every conjunct left in the filter. Weighed against the read
//! of one index the block would take, as [`conditions::picked`](super::conditions::picked)
//! has it.

use super::choose::{self, Guess, MERGED_INDEXES, MET_SHARE, TRIAL_SHARE};
use super::estimate::{self, Gathered, Read, Word};
use super::index::{self, Candidate};
use super::{
    Access, Analysed, Choices, Counts, Cx, Merged, Part, Pick, Skipped, Source, numbers, order,
};
use crate::engine::Connector;
use crate::model::tables::{Table, Tx};
use crate::sql::Error;
use crate::sql::expr::Bound;

/// A merged read taken: its access; the places of the conjuncts its parts answer, which leave
/// the filter (an `AND`'s; an `OR`'s none, since it stays whole); its ranges, all its parts';
/// and its read as the estimate has it, where its block is estimated.
pub(super) struct Chosen {
    pub(super) access: Access,
    pub(super) answered: Vec<usize>,
    pub(super) ranges: usize,
    pub(super) read: Read,
    /// What reading it costs, its filter aside, where it was weighed.
    pub(super) reading: f64,
}

/// A merged read's parts as weighed: each a candidate, the rows it gathers, whether their
/// ranges were counted, and whether they are numbered.
struct Weighed<'a> {
    parts: Vec<&'a Candidate>,
    rows: Vec<f64>,
    counted: bool,
    numbered: bool,
}

/// The read of `table`, the source at `s` of the guess, its columns at `start` in the row the
/// conjuncts read, through several indexes, where one is taken (`docs/sql-new-reads-plan.md`,
/// section 11), in `tx` by `choices`, over its own conjuncts `list`, the first `written` of them written
/// and each one's family; `single` the index of the read
/// of one index the block would take (`None`: the rule's, its first candidate, or with none a
/// scan), and `weigh` that read's estimate given a guess, its candidate (`None`: the scan), its
/// cost with the filter it leaves, as a merged read's is weighed.
/// `numbers` is the block's guess where it is estimated; else, where the choices read numbers,
/// a merged read can be made and the table is a block's one `source`, its numbers are
/// gathered; `counts` the counts of the block's
/// candidates the pick read (`numbers::pick`), in the order of `index::candidates`, which an
/// `AND`'s parts take rather than count again. Under a `tail`'s keys and window, none: an
/// index read in their order may stand (`order::access`).
///
/// - **An `OR`** of at most `MERGED_INDEXES` arms, each of whose own conjuncts some index
///   takes: a part an arm, its best candidate (the rule's, or the cheapest where the guess
///   gives rows). Taken by cost against `single` where its parts are numbered (counted, a
///   unique whole key, or analysed) and `NewReads::or_by_cost`; else only where the block
///   would scan.
/// - **An `AND`**: the candidate of `single`, then each other candidate whose index is
///   another and whose answered conjuncts and families are disjoint from those before, in the
///   rule's order, up to `MERGED_INDEXES` parts, each where reading it costs no more than
///   `MET_SHARE` of `single`'s cost (`NewReads::met_share`) and the parts met cost less than
///   before; taken where its parts are numbered and it costs less than `single`.
/// - **Past an index's first column** (section 12), where neither is taken: each index of two
///   columns or more whose first no conjunct takes (`index::past_first`), costing a hop (a
///   search, and a row by id where its entries do not give the first column's value) and a
///   search a range for each value of its first column, then a
///   slot a row and the rows by id. Analysed, taken by cost where `EXPECTED_TIMES` times that
///   is within `single`'s cost, its budget `EXPECTED_TIMES` times the statistics' values; not
///   analysed, where the block's read costs no less than the scan (it would scan, or its one
///   index's read is no cheaper: gate 2), on trial (`NewReads::on_trial`), its budget the hops
///   `TRIAL_SHARE` of the scan pays for, estimated as the scan it gives up onto.
/// - **The margin off**: the first `OR` that can be merged, else an `AND` of every disjoint
///   candidate, else the first skip with no budget, whatever they cost.
///
/// Never where the read is a made one, nor under a test's `Pick::Nth` with the margin on; the
/// caller never asks of a read in an index's order.
#[allow(clippy::too_many_arguments)]
#[inline(never)]
pub(super) fn read<C: Connector>(
    (tx, choices): (&Tx<C>, &Choices),
    (table, s, start): (&Table, usize, usize),
    source: Option<(&Cx<'_, C>, &Source)>,
    (list, written, families): (&[&Bound], usize, &[Option<usize>]),
    single: Option<&str>,
    tail: bool,
    (numbers, counts): (Option<&Guess<'_>>, &[Option<f64>]),
    weigh: impl Fn(&Guess<'_>, Option<&Candidate>) -> Read,
) -> Result<Option<Chosen>, Error> {
    let new_reads = choices.new_reads();
    if tail || !(new_reads.merged || new_reads.skipped) {
        return Ok(None);
    }
    // A test's `Pick::Nth` runs its candidate's plan, the margin off aside.
    if new_reads.margin && matches!(choices.picking(), Pick::Nth(_)) {
        return Ok(None);
    }
    let collations = tx.db().collations();
    if index::made_looked(table, start, collations, list).is_some() {
        return Ok(None);
    }
    // Each written `OR` whose every arm some index takes: its arms' own conjuncts and their
    // candidates.
    let mut ors: Vec<Vec<(Vec<&Bound>, Vec<Candidate>)>> = Vec::new();
    for conjunct in &list[..written * usize::from(new_reads.merged)] {
        let Some(operands) = or_arms(conjunct) else {
            continue;
        };
        if operands.len() > MERGED_INDEXES {
            continue;
        }
        let arms: Vec<(Vec<&Bound>, Vec<Candidate>)> = (operands.iter())
            .map(|arm| {
                let own = and_parts(arm);
                let candidates = match index::made_looked(table, start, collations, &own) {
                    Some(_) => Vec::new(),
                    None => index::candidates(table, start, collations, &own),
                };
                (own, candidates)
            })
            .collect();
        if arms.iter().all(|(_, candidates)| !candidates.is_empty()) {
            ors.push(arms);
        }
    }
    // The candidates of the whole block, the read of one index among them, for an `AND`.
    let all = index::candidates(table, start, collations, list);
    let single_at = match single {
        Some(name) => all.iter().position(|c| c.index == name),
        None if all.is_empty() => None,
        None => Some(0),
    };
    let single = single_at.map(|at| all[at].index.as_str());
    let and_possible = new_reads.merged && single_at.is_some() && all.len() > 1;
    // Past an index's first column (section 12).
    let skips = match new_reads.skipped {
        true => index::past_first(table, start, collations, list),
        false => Vec::new(),
    };
    if ors.is_empty() && !and_possible && skips.is_empty() {
        return Ok(None);
    }
    let forced = !new_reads.margin;
    // The guess: the block's, or the table's numbers gathered where the choices read them.
    let numbers_read =
        choices.counted() != Counts::Never || choices.analysed() != Analysed::Ignored;
    let gathered = match (numbers, source) {
        (None, Some((cx, source))) if numbers_read && !forced => {
            Some(numbers::gather(cx, std::slice::from_ref(source))?)
        }
        _ => None,
    };
    let made;
    let guess = match (numbers, &gathered) {
        (Some(guess), _) => Some(guess),
        (None, Some(n)) => {
            let (_, source) = source.expect("gathered for a block's one source");
            let one = std::slice::from_ref(source);
            made = Guess::new(one, &[0], &n.lengths, &n.statistics, collations, n.tuning);
            Some(&made)
        }
        (None, None) => None,
    };
    let shares: Vec<f64> = match guess {
        Some(guess) => list.iter().map(|b| guess.share(b)).collect(),
        None => Vec::new(),
    };
    let costs: Vec<f64> = list.iter().map(|b| estimate::conjunct_cost(b)).collect();
    let single_read = guess.map(|guess| weigh(guess, single_at.map(|at| &all[at])));
    let single_cost = single_read.map_or(f64::INFINITY, |r| r.cost);
    // A part's rows where its ranges are not counted: its statistics', else the guess's.
    let rows_of = |guess: &Guess<'_>, own: &[&Bound], fams: &[Option<usize>], c: &Candidate| {
        let shares: Vec<f64> = own.iter().map(|b| guess.share(b)).collect();
        let ranges = c.ranges.len() as f64;
        let analysed = match &c.pointed {
            Some(pointed) if guess.analysed(s) && !c.unique => {
                let rest: Vec<usize> = (c.walk.answered.iter().copied())
                    .filter(|a| !pointed.answered.contains(a))
                    .collect();
                let rest = estimate::weighed(&shares, fams, &rest);
                guess.analysed_rows(s, pointed, ranges, rest)
            }
            _ => None,
        };
        analysed.unwrap_or_else(|| {
            let answered = estimate::weighed(&shares, fams, &c.walk.answered);
            choose::gathered(guess.length(s), answered, ranges, c.unique)
        })
    };
    // What reading a part's slots costs: its searches and its rows' slots.
    let part_cost = |guess: &Guess<'_>, c: &Candidate, rows: f64| {
        let search = guess.search(s, &c.index, index::key_columns(&c.ranges));
        search * c.ranges.len() as f64 + choose::slots(guess.tuning(), rows)
    };
    // What a merged read costs: its parts' slots, then its rows by id or the table's length,
    // and its filter's conjuncts for them.
    let cost_of = |guess: &Guess<'_>, w: &Weighed<'_>, all: bool, filter: &[usize]| {
        let length = guess.length(s);
        let reading: f64 = (w.parts.iter().zip(&w.rows))
            .map(|(c, &rows)| part_cost(guess, c, rows))
            .sum();
        let rows = rows_merged(length, &w.rows, all);
        let filtering = estimate::evaluated(filter, &costs, rows, |before| {
            estimate::weighed(&shares, families, before)
        });
        let by_id = choose::by_id(guess.tuning(), length);
        let reading = reading + (by_id * rows).min(length);
        (rows, reading, reading + filtering)
    };
    let written_places: Vec<usize> = (0..written).collect();
    let mut best: Option<(f64, Chosen)> = None;
    // Each `OR`.
    for arms in &ors {
        let parts: Vec<&Candidate> = (arms.iter())
            .map(|(own, candidates)| match guess.filter(|_| !forced) {
                // The cheapest candidate of the arm, the first of equal costs.
                Some(guess) => {
                    let fams = vec![None; own.len()];
                    let by_id = choose::by_id(guess.tuning(), guess.length(s));
                    let cost = |c: &Candidate| {
                        let rows = rows_of(guess, own, &fams, c);
                        part_cost(guess, c, rows) + (by_id * rows).min(guess.length(s))
                    };
                    let mut pick = &candidates[0];
                    let mut least = cost(pick);
                    for c in &candidates[1..] {
                        let cost = cost(c);
                        if cost < least {
                            (pick, least) = (c, cost);
                        }
                    }
                    pick
                }
                None => &candidates[0],
            })
            .collect();
        let ranges = parts.iter().map(|c| c.ranges.len()).sum();
        let Some(guess) = guess else {
            // Nothing to weigh by: taken forced, or where the block would scan.
            if forced || single.is_none() {
                let chosen = Chosen {
                    access: merged_access(&parts, false),
                    answered: Vec::new(),
                    ranges,
                    read: Read::NONE,
                    reading: f64::NAN,
                };
                keep(&mut best, 0.0, chosen);
                break;
            }
            continue;
        };
        let rows: Vec<f64> = (arms.iter().zip(&parts))
            .map(|((own, _), c)| rows_of(guess, own, &vec![None; own.len()], c))
            .collect();
        let w = number((tx, choices), (table, s), guess, parts, rows)?;
        let (rows, reading, cost) = cost_of(guess, &w, false, &written_places);
        let taken = forced
            || match w.numbered && new_reads.or_by_cost {
                true => cost < single_cost,
                false => single.is_none(),
            };
        if taken {
            let chosen = Chosen {
                access: merged_access(&w.parts, false),
                answered: Vec::new(),
                ranges,
                read: merged_read((guess, s), &shares, families, written, &w, rows, cost),
                reading,
            };
            keep(&mut best, cost, chosen);
            if forced {
                break;
            }
        }
    }
    // An `AND`, where no `OR` was forced: each part's rows its count where the pick counted
    // it, else as guessed; none counted here.
    let count_of = |c: &Candidate| {
        let k = all.iter().position(|a| std::ptr::eq(a, c))?;
        counts.get(k).copied().flatten()
    };
    let and_rows = |guess: &Guess<'_>, c: &Candidate| {
        count_of(c).unwrap_or_else(|| rows_of(guess, list, families, c))
    };
    if let Some(at) = single_at
        && and_possible
        && !(forced && best.is_some())
    {
        let fams_of = |c: &Candidate| -> Vec<usize> {
            (c.walk.answered.iter())
                .filter_map(|&a| families[a])
                .collect()
        };
        let mut parts: Vec<&Candidate> = vec![&all[at]];
        let mut answered: Vec<usize> = all[at].walk.answered.clone();
        let mut fams: Vec<usize> = fams_of(&all[at]);
        let mut current = single_read.map(|r| r.cost);
        for (k, c) in all.iter().enumerate() {
            if parts.len() == MERGED_INDEXES {
                break;
            }
            let disjoint = k != at
                && !c.walk.answered.is_empty()
                && parts.iter().all(|p| p.index != c.index)
                && c.walk.answered.iter().all(|a| !answered.contains(a))
                && fams_of(c).iter().all(|f| !fams.contains(f));
            if !disjoint {
                continue;
            }
            if let (Some(guess), false) = (guess, forced) {
                let rows = and_rows(guess, c);
                if new_reads.met_share && part_cost(guess, c, rows) > MET_SHARE * single_cost {
                    continue;
                }
                let mut with = parts.clone();
                with.push(c);
                let rows = with.iter().map(|p| and_rows(guess, p)).collect();
                let w = Weighed {
                    parts: with,
                    rows,
                    counted: false,
                    numbered: false,
                };
                let mut met = answered.clone();
                met.extend(&c.walk.answered);
                let (_, _, cost) = cost_of(guess, &w, true, &filter_of(written, &met));
                if current.is_some_and(|b| cost >= b) {
                    continue;
                }
                current = Some(cost);
            }
            parts.push(c);
            answered.extend(&c.walk.answered);
            fams.extend(fams_of(c));
        }
        if parts.len() > 1 {
            answered.sort_unstable();
            let filter = filter_of(written, &answered);
            let ranges = parts.iter().map(|c| c.ranges.len()).sum();
            match guess {
                Some(guess) => {
                    let analysed = |c: &Candidate| {
                        (guess.statistic(s))
                            .is_some_and(|st| st.rows() > 0 && st.values(&c.index).is_some())
                    };
                    let w = Weighed {
                        rows: parts.iter().map(|p| and_rows(guess, p)).collect(),
                        counted: parts.iter().all(|p| count_of(p).is_some()),
                        numbered: (parts.iter())
                            .all(|p| count_of(p).is_some() || p.unique || analysed(p)),
                        parts,
                    };
                    let (rows, reading, cost) = cost_of(guess, &w, true, &filter);
                    if forced || (w.numbered && cost < single_cost) {
                        let read =
                            merged_read((guess, s), &shares, families, written, &w, rows, cost);
                        let chosen = Chosen {
                            access: merged_access(&w.parts, true),
                            answered,
                            ranges,
                            read,
                            reading,
                        };
                        keep(&mut best, cost, chosen);
                    }
                }
                None if forced => {
                    let chosen = Chosen {
                        access: merged_access(&parts, true),
                        answered,
                        ranges,
                        read: Read::NONE,
                        reading: f64::NAN,
                    };
                    keep(&mut best, 0.0, chosen);
                }
                None => {}
            }
        }
    }
    // Past an index's first column, where nothing above was taken.
    if best.is_none() && !skips.is_empty() {
        let columns = table.columns();
        // The values of an index's first column: the statistics', else the guess's.
        let values = |guess: &Guess<'_>, c: &Candidate| {
            let length = guess.length(s);
            match guess.rows_a_value(s, &c.index, 1) {
                Some(rows) => (Some((length / rows.max(1.0)).max(1.0)), true),
                None => {
                    let ix = table.indexes().find(|ix| ix.name() == c.index);
                    let first = ix.and_then(|ix| {
                        columns.iter().position(|col| col.name() == ix.columns()[0])
                    });
                    (first.map(|p| guess.values(start + p).max(1.0)), false)
                }
            }
        };
        for c in &skips {
            let Some(guess) = guess else {
                if forced {
                    let chosen = Chosen {
                        access: skipped_access(c, None),
                        answered: Vec::new(),
                        ranges: c.ranges.len(),
                        read: Read::NONE,
                        reading: f64::NAN,
                    };
                    keep(&mut best, 0.0, chosen);
                    break;
                }
                continue;
            };
            let length = guess.length(s);
            let by_id = choose::by_id(guess.tuning(), length);
            let weight = estimate::weighed(&shares, families, &c.walk.answered);
            let rows = choose::gathered(length, weight, c.ranges.len() as f64, false);
            let search = guess.search(s, &c.index, 1 + index::key_columns(&c.ranges));
            // A hop: a search of the first column, and its row by id where the index's entries
            // do not give the column's value (section 14, as `exec::skipped_ids` reads it);
            // then a search a range.
            let hop_row = match table.entry_value(&c.index) {
                true => 0.0,
                false => by_id,
            };
            let per_value = guess.search(s, &c.index, 1) + hop_row + search * c.ranges.len() as f64;
            let after = choose::slots(guess.tuning(), rows) + (by_id * rows).min(length);
            let filtering = estimate::evaluated(&written_places, &costs, rows, |before| {
                estimate::weighed(&shares, families, before)
            });
            let (values, analysed) = values(guess, c);
            let reading = values.unwrap_or(1.0) * per_value + after;
            let cost = reading + filtering;
            let w = Weighed {
                parts: Vec::new(),
                rows: Vec::new(),
                counted: false,
                numbered: analysed,
            };
            let read = merged_read((guess, s), &shares, families, written, &w, rows, cost);
            let times = order::expected_times();
            // The scan a skip on trial gives up onto, whatever the block would read.
            let scan = weigh(guess, None);
            let budget = match (forced, analysed) {
                (true, _) => Some(None),
                (false, true) if times * cost <= single_cost => {
                    let values = values.expect("analysed");
                    Some(Some((times * values).ceil() as u64))
                }
                // On trial where the block's read costs no less than the scan (gate 2: where it
                // would scan, and where its one index's read is no cheaper).
                (false, false) if new_reads.on_trial && single_cost >= scan.cost => {
                    let hops = (TRIAL_SHARE * scan.cost / per_value).floor();
                    (hops >= 1.0).then_some(Some(hops as u64))
                }
                _ => None,
            };
            let Some(budget) = budget else {
                continue;
            };
            // On trial, it gives up onto the scan whose share it spends: estimated as the scan,
            // what reading it costs the scan's read, its filter aside (`weigh` gives it with it).
            let (read, reading) = match analysed || forced {
                false => {
                    let tuning = guess.tuning();
                    (scan, choose::read_cost(tuning, length, None, length, 0.0))
                }
                true => (read, reading),
            };
            let chosen = Chosen {
                access: skipped_access(c, budget),
                answered: Vec::new(),
                ranges: c.ranges.len(),
                read,
                reading,
            };
            keep(&mut best, read.cost, chosen);
            if forced || !analysed {
                break;
            }
        }
    }
    // Where the block is not estimated, its read holds no estimate.
    Ok(best.map(|(_, mut chosen)| {
        if numbers.is_none() {
            chosen.read = Read::NONE;
        }
        chosen
    }))
}

/// `parts` of a merged read of `table` in `cx` as weighed: their ranges counted where the
/// choices count them ([`numbers::merged_counting`]), else their `rows` as guessed.
fn number<'a, C: Connector>(
    (tx, choices): (&Tx<C>, &Choices),
    (table, s): (&Table, usize),
    guess: &Guess<'_>,
    parts: Vec<&'a Candidate>,
    rows: Vec<f64>,
) -> Result<Weighed<'a>, Error> {
    let length = guess.length(s) as u64;
    let (counted, numbered) = numbers::merged_counting(choices, guess, s, length, &parts);
    let rows = match counted {
        true => numbers::count_parts(tx, table, &parts)?,
        false => rows,
    };
    Ok(Weighed {
        parts,
        rows,
        counted,
        numbered,
    })
}

/// Keeps `chosen` of `cost` where nothing is kept or it costs less than what is.
fn keep(best: &mut Option<(f64, Chosen)>, cost: f64, chosen: Chosen) {
    if best.as_ref().is_none_or(|(b, _)| cost < *b) {
        *best = Some((cost, chosen));
    }
}

/// An `OR`'s arms, where `conjunct` is one.
fn or_arms(conjunct: &Bound) -> Option<&[Bound]> {
    match conjunct {
        Bound::Logical {
            op: sqlparse::ast::LogicalOp::Or,
            operands,
        } => Some(operands),
        _ => None,
    }
}

/// An arm's own conjuncts: the operands of its `AND`s, to any depth, else the arm.
fn and_parts(arm: &Bound) -> Vec<&Bound> {
    let mut out = Vec::new();
    let mut stack = vec![arm];
    while let Some(b) = stack.pop() {
        match b {
            Bound::Logical {
                op: sqlparse::ast::LogicalOp::And,
                operands,
            } => stack.extend(operands.iter().rev()),
            other => out.push(other),
        }
    }
    out
}

/// The places of the conjuncts written, of `written`, that `answered` leaves.
fn filter_of(written: usize, answered: &[usize]) -> Vec<usize> {
    (0..written).filter(|i| !answered.contains(i)).collect()
}

/// The rows a merged read reads of a table of `length` rows, its parts gathering `rows`:
/// joined, their sum, no more than the table; met, the table times each part's share, the
/// parts taken as independent.
fn rows_merged(length: f64, rows: &[f64], all: bool) -> f64 {
    match all {
        false => rows.iter().sum::<f64>().min(length),
        true if length > 0.0 => {
            length * rows.iter().map(|r| (r / length).min(1.0)).product::<f64>()
        }
        true => 0.0,
    }
}

/// The access of a skip along `candidate`'s index, giving up after `budget` hops.
fn skipped_access(candidate: &Candidate, budget: Option<u64>) -> Access {
    Access::Skipped(Box::new(Skipped {
        index: candidate.index.clone(),
        ranges: candidate.ranges.clone(),
        budget,
    }))
}

/// The access of `parts`, met where `all`.
fn merged_access(parts: &[&Candidate], all: bool) -> Access {
    let parts = (parts.iter())
        .map(|c| Part {
            index: c.index.clone(),
            ranges: c.ranges.clone(),
        })
        .collect();
    Access::Merged(Box::new(Merged { parts, all }))
}

/// A merged read as the estimate has it: the `rows` it reads, those its filter keeps (the
/// conjuncts written, as any read of the block keeps them), and its `cost`.
fn merged_read(
    (guess, s): (&Guess<'_>, usize),
    shares: &[f64],
    families: &[Option<usize>],
    written: usize,
    w: &Weighed<'_>,
    rows: f64,
    cost: f64,
) -> Read {
    let word = match (w.counted, w.numbered) {
        (true, _) => Word::Counted,
        (false, true) => Word::Statistics,
        (false, false) => Word::Guessed,
    };
    let all: Vec<usize> = (0..written).collect();
    let kept = guess.length(s) * estimate::weighed(shares, families, &all);
    Read::sound(Gathered { rows, word }, kept.min(rows), cost)
}
