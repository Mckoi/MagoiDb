//! Running a join (`docs/sql-joins-plan.md`, sections 7 to 9 and 11): the loops.
//!
//! - **The joined row is one buffer**, the sources' columns side by side in the order
//!   written; each step writes its row at its start, so that every filter reads it as
//!   any row.
//! - **The first step** is read once, as a one-table query's source; each row its filter
//!   keeps is an outer row for the second. Where it is a subquery in `FROM`, which pushes its
//!   rows, the loops are entered once for each as it is made ([`Loops::passed`],
//!   `docs/sql-from-rows-plan.md`, section 3).
//! - **A later step** is first read when the first outer row reaches it. A held one is
//!   read once and the rows its filter keeps are held, up to the budget of bytes the
//!   statement's held tables take together; past it the rows kept are dropped and it is
//!   read again for each outer row. A looked-up one reads its index at the ranges made
//!   from each outer row. Each row is then tried against what is left of its own
//!   conjuncts and against the joining ones.
//! - **Every read gives its rows in row id order**: a scan does, the ids of an index's
//!   ranges are sorted and then read each by its id or by one walk of the table, as
//!   [`by_id`] says, and a held table keeps the order it was read in.
//! - **A group** (section 11) is a flag: cleared when an outer row reaches its first
//!   step (once the conjuncts before it pass; if they do not, it has no match), set when
//!   a combination passes its last step's conjuncts. When its first step has no more rows
//!   and the flag is clear, NULLs go into each of its steps' columns, and the loops go on
//!   from after its last step, once. The conjuncts that wait for a group are evaluated
//!   once it is finished, its rows or its NULLs in place: they can drop a match, which
//!   stays a match, and the row of NULLs.
//! - **No recursion**: the loops are a list of frames, a step's place and its cursor.
//! - **The first step in its index's order** (`docs/sql-ordered-reads-plan.md`, section 4):
//!   where the plan reads the loops in their keys' order, the first step's ranges are read
//!   in turn as the index gives their ids (the ranges last to first, backwards, for a
//!   reverse order), each row by its id as it comes, no id gathered ([`Stream::InOrder`]);
//!   the loops count the rows it reads, and past a budget they stop and say so.

use std::ops::ControlFlow;

use super::memory::Charge;
use super::{
    Entry, Factor, Fetch, RowsIter, Span, bounds, by_id, keeps, made, no_row, note, passes,
};
use crate::engine::{self, Connector};
use crate::model::tables::{Collations, StoredBlob, Table, Tx, Value};
use crate::sql::Error;
use crate::sql::expr::Bound;
use crate::sql::expr::eval::{Env, eval};
use crate::sql::names;
use crate::sql::plan::choose::{BATCH_FIRST, BATCH_IDS, KEPT_LOOKUPS, batch_rows};
use crate::sql::plan::index::{Made, Template, ranges_for};
use crate::sql::plan::{Access, Derived, Fill, Ids, Keyed, Range, Reading, Source, Step};

/// The bytes a held row is counted as taking: a fixed number for each value, and the
/// bytes of a TEXT or a BLOB, or of a reference to one.
pub(in crate::sql) fn held_bytes(row: &[Value]) -> u64 {
    let fixed = std::mem::size_of::<Value>() as u64;
    row.iter()
        .map(|v| {
            fixed
                + match v {
                    Value::Text(t) => t.len() as u64,
                    Value::Blob(b) => b.len() as u64,
                    Value::Stored(_) => std::mem::size_of::<StoredBlob>() as u64,
                    _ => 0,
                }
        })
        .sum()
}

/// The key a lookup of `templates` is kept by for `row`, the joined row in hand, its values
/// known from it `known` (`docs/sql-new-reads-plan.md`, section 6): the bytes of every value
/// of the outer row its templates read, in their order, as `subquery::key_of` makes them; the
/// rest of a template's values are the run's. `None` where a known value failed, or the key
/// is past `subquery::KEPT_BYTES`.
fn lookup_key(templates: &[Template], row: &[Value], known: &[Option<Value>]) -> Option<Vec<u8>> {
    use crate::sql::plan::index::{Form, Operand};
    let mut values = Vec::new();
    let outer = |operand: &Operand, values: &mut Vec<Value>| {
        if let Operand::Outer(p) = operand {
            values.push(row[*p].clone());
        }
    };
    for (i, t) in templates.iter().enumerate() {
        match &t.form {
            Form::Compare { value, .. } => values.push(row[*value].clone()),
            Form::Between { low, high, .. } => {
                outer(low, &mut values);
                outer(high, &mut values);
            }
            Form::In(list) => list.iter().for_each(|(o, _)| outer(o, &mut values)),
            Form::Value {
                value: Operand::Known(_),
                ..
            }
            | Form::Stem { .. } => values.push(known.get(i)?.clone()?),
            _ => {}
        }
    }
    super::subquery::key_of(&values, None)
}

/// The key of `rows` by `keyed` (`docs/sql-new-reads-plan.md`, section 4): the places of
/// the rows whose key has no NULL, sorted by the key's columns as an index orders them, in
/// each part's collation, and then by place (the sort is stable); [`Key::Dropped`] where a
/// part's values are not of one type, which a plan of one type never gives.
fn made_key(
    keyed: &Keyed,
    rows: &[Vec<Value>],
    collations: &Collations,
    held: Option<&[usize]>,
) -> Key {
    let at = |column: usize| held_at(held, column);
    let mut places: Vec<usize> = (0..rows.len())
        .filter(|&i| keyed.parts.iter().all(|p| !rows[i][at(p.column)].is_null()))
        .collect();
    if let Some(&first) = places.first() {
        let one_type = keyed.parts.iter().all(|part| {
            let kind = std::mem::discriminant(&rows[first][at(part.column)]);
            (places.iter()).all(|&i| std::mem::discriminant(&rows[i][at(part.column)]) == kind)
        });
        if !one_type {
            note::key_dropped();
            return Key::Dropped;
        }
    }
    places.sort_by(|&a, &b| {
        (keyed.parts.iter())
            .map(|part| {
                let (x, y) = (&rows[a][at(part.column)], &rows[b][at(part.column)]);
                (collations.compare(part.collation.as_deref(), x, y))
                    .expect("values of one type, in a collation the handle has")
            })
            .find(|o| o.is_ne())
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    Key::Made(places)
}

/// The place in a held row of a table's column at `column`: its place among the columns
/// `held` holds (`docs/sql-new-reads-plan.md`, section 13), sorted, or, holding every one, the
/// column's own.
fn held_at(held: Option<&[usize]>, column: usize) -> usize {
    match held {
        None => column,
        Some(held) => (held.binary_search(&column)).expect("a held row holds the key's columns"),
    }
}

/// The joined rows of `steps`, in the loops' order, each given to `each`, which can stop
/// the loops; `fills` the groups, every expression evaluated in `env`, `factor` the two
/// reads' and `budget` the bytes the held tables may take together.
pub(super) fn rows<C: Connector>(
    tx: &Tx<C>,
    steps: &[Step],
    fills: &[Fill],
    env: Env<'_>,
    factor: Factor,
    budget: u64,
    mut each: impl FnMut(Vec<Value>) -> Result<ControlFlow<()>, Error>,
) -> Result<(), Error> {
    let mut loops = Loops::new(tx, views(steps), fills, env, factor, budget, u64::MAX);
    loops.run(&mut each)
}

/// Each of `steps` as it is planned ([`View::of`]). Not inlined: the frame of [`rows`],
/// under a subquery's run at every level, does not hold the iterator.
#[inline(never)]
pub(super) fn views(steps: &[Step]) -> Vec<View<'_>> {
    steps.iter().map(View::of).collect()
}

/// A step as the loops read it (`docs/sql-ordered-reads-plan.md`, section 6): its source,
/// where its columns start in the joined row, its read, and whether its read is in its
/// index's order, so that either a join's own steps or a fallback's reads, each borrowing
/// its source from the join's steps, are read alike.
#[derive(Clone)]
pub(super) struct View<'a> {
    pub(super) source: &'a Source,
    pub(super) start: usize,
    pub(super) read: &'a Reading,
    pub(super) in_order: bool,
    /// How a table's rows are read (`docs/sql-new-reads-plan.md`, section 13), made once a
    /// run; `None` for any other source.
    pub(super) fetch: Option<Fetch<'a>>,
}

impl<'a> View<'a> {
    /// `step` as it is planned: read in its index's order where its access says, as only
    /// a first step's can, or a lookup's ids say, a link of a chain's (section 7).
    pub(super) fn of(step: &'a Step) -> Self {
        let in_order = matches!(
            step.read,
            Reading::Held {
                access: Access::Index {
                    ids: Ids::InIndexOrder | Ids::InReverseOrder,
                    ..
                } | Access::Made {
                    ids: Ids::InIndexOrder | Ids::InReverseOrder,
                    ..
                },
                ..
            } | Reading::Lookup {
                ids: Ids::InIndexOrder | Ids::InReverseOrder,
                ..
            }
        );
        View {
            source: &step.source,
            start: step.start,
            read: &step.read,
            in_order,
            fetch: fetch_of(&step.source),
        }
    }
}

/// How the rows of `source`, a table of the partition, are read, as its block names it.
pub(super) fn fetch_of(source: &Source) -> Option<Fetch<'_>> {
    match source {
        Source::Table(table, alias) => Some(Fetch::of(table, alias)),
        _ => None,
    }
}

/// [`rows`] of `views`, the first step's rows read no more than `first` where given: whether
/// the loops gave up there before `each` stopped them (`docs/sql-ordered-reads-plan.md`,
/// section 6).
#[allow(clippy::too_many_arguments)]
pub(super) fn rows_viewed<C: Connector>(
    tx: &Tx<C>,
    views: Vec<View<'_>>,
    fills: &[Fill],
    env: Env<'_>,
    factor: Factor,
    budget: u64,
    first: Option<u64>,
    mut each: impl FnMut(Vec<Value>) -> Result<ControlFlow<()>, Error>,
) -> Result<bool, Error> {
    let first = first.unwrap_or(u64::MAX);
    let mut loops = Loops::new(tx, views, fills, env, factor, budget, first);
    loops.run(&mut each)?;
    Ok(loops.gave_up)
}

/// Whether `ranges` are one range unbounded at both ends: an index read whole.
pub(super) fn is_whole(ranges: &[Range]) -> bool {
    matches!(
        ranges,
        [Range {
            from: std::ops::Bound::Unbounded,
            to: std::ops::Bound::Unbounded
        }]
    )
}

/// The width of the joined row of `steps`.
pub(super) fn width(steps: &[Step]) -> usize {
    steps.iter().map(|s| s.source.columns().len()).sum()
}

/// The entries of a range in hand: each id, with the first value its slot gives where the
/// index is read alone (`docs/sql-new-reads-plan.md`, section 14), else none.
type IdsIter<'a> = Box<dyn Iterator<Item = Result<(u64, Option<Value>), engine::Error>> + 'a>;

/// An open read of a table, giving its rows in row id order, or in its index's.
enum Stream<'a> {
    /// The one row of a subquery in `FROM` in hand ([`Loops::passed`]), until it is given.
    One(Option<Vec<Value>>),
    /// The rows of `ranges` of `index` in the index's order, or its reverse: each range's
    /// ids in turn as the index gives them, each row read by its id as it comes, no id
    /// gathered (`docs/sql-ordered-reads-plan.md`, section 4).
    InOrder(Box<InOrder<'a>>),
    Empty,
    /// A scan: every row.
    Scan(RowsIter<'a>),
    /// Rows made whole: a system table's, a subquery's in `FROM`, an index's read alone, a
    /// batch's for one outer row.
    Made {
        rows: std::vec::IntoIter<Vec<Value>>,
        _charge: Charge<'a>,
    },
    /// The rows of sorted ids, each read by its id.
    ById {
        fetch: Fetch<'a>,
        ids: std::vec::IntoIter<u64>,
    },
    /// The rows of sorted ids, by one walk of the table from the first of them on,
    /// nothing read after the last.
    Walk {
        fetch: Fetch<'a>,
        rows: RowsIter<'a>,
        ids: std::vec::IntoIter<u64>,
    },
}

/// Where a read in an index's order is: its table, the index, the ranges and whether they
/// are read last to first, the next range's place, and the ids of the range in hand, each
/// row made from its entry where the index is read alone.
struct InOrder<'a> {
    fetch: Fetch<'a>,
    index: &'a str,
    ranges: std::borrow::Cow<'a, [Range]>,
    backward: bool,
    at: usize,
    ids: Option<IdsIter<'a>>,
}

impl<'a> InOrder<'a> {
    /// The next row of the read, or `None` past its last range. Not inlined: a frame of its
    /// own, under a subquery's run at every level.
    #[inline(never)]
    fn next<C: Connector>(&mut self, tx: &'a Tx<C>) -> Result<Option<Vec<Value>>, Error> {
        loop {
            if let Some(ids) = &mut self.ids {
                match ids.next() {
                    Some(entry) => return self.row_of(tx, entry?).map(Some),
                    None => self.ids = None,
                }
            }
            if self.at == self.ranges.len() {
                return Ok(None);
            }
            let range = match self.backward {
                true => &self.ranges[self.ranges.len() - 1 - self.at],
                false => &self.ranges[self.at],
            };
            self.at += 1;
            let (from, to) = bounds(range);
            let table = self.fetch.table;
            let alone = self.fetch.alone(self.index).is_some();
            self.ids = Some(match (alone, self.backward) {
                (true, true) => Box::new(tx.index_entries_rev(table, self.index, from, to)?),
                (true, false) => Box::new(tx.index_entries(table, self.index, from, to)?),
                (false, true) => Box::new(
                    (tx.index_range_rev(table, self.index, from, to)?)
                        .map(|id| id.map(|id| (id, None))),
                ),
                (false, false) => Box::new(
                    (tx.index_range(table, self.index, from, to)?)
                        .map(|id| id.map(|id| (id, None))),
                ),
            });
        }
    }

    /// The row of the entry `(id, first)` of the range in hand: made from it where the index is
    /// read alone, else read by its id.
    fn row_of<C: Connector>(
        &self,
        tx: &'a Tx<C>,
        (id, first): (u64, Option<Value>),
    ) -> Result<Vec<Value>, Error> {
        match self.fetch.alone(self.index) {
            Some(alone) => {
                let r = match self.backward {
                    true => self.ranges.len() - self.at,
                    false => self.at - 1,
                };
                self.fetch
                    .entry_row(tx, alone, (id, first), &self.ranges[r])
            }
            None => self.fetch.get(tx, id),
        }
    }
}

impl<'a> Stream<'a> {
    fn next<C: Connector>(&mut self, tx: &'a Tx<C>) -> Result<Option<Vec<Value>>, Error> {
        match self {
            Stream::Empty => Ok(None),
            Stream::One(row) => Ok(row.take()),
            Stream::InOrder(read) => read.next(tx),
            Stream::Scan(rows) => match rows.next() {
                None => Ok(None),
                Some(item) => {
                    let (_, values) = item?;
                    note::walked();
                    Ok(Some(values))
                }
            },
            Stream::Made { rows, .. } => Ok(rows.next()),
            Stream::ById { fetch, ids } => match ids.next() {
                None => Ok(None),
                Some(id) => Ok(Some(fetch.get(tx, id)?)),
            },
            Stream::Walk { fetch, rows, ids } => {
                let table = fetch.table;
                let Some(wanted) = ids.next() else {
                    return Ok(None);
                };
                loop {
                    let Some(item) = rows.next() else {
                        return Err(no_row(tx, table, wanted));
                    };
                    let (id, values) = item?;
                    note::walked();
                    if id < wanted {
                        continue;
                    }
                    if id > wanted {
                        return Err(no_row(tx, table, wanted));
                    }
                    return Ok(Some(values));
                }
            }
        }
    }
}

/// What a later step holds.
enum Held {
    /// Not read yet: no outer row has reached it.
    Unread,
    /// Its rows its filter keeps, in row id order, and their key where the plan keys them.
    Rows(Vec<Vec<Value>>, Key),
    /// Past the budget: read again for each outer row.
    Again,
}

/// A held table's key (`docs/sql-new-reads-plan.md`, section 4), made at its first probe.
enum Key {
    /// Not made yet, or not keyed.
    Unmade,
    /// The places of the held rows whose key has no NULL, sorted by the key's columns and
    /// then by place, so that the rows of one key come in held order.
    Made(Vec<usize>),
    /// Not made: its bytes past the budget, or its values not of one type. Every held row is
    /// tried.
    Dropped,
}

/// How many rows the loops try between two looks at the statement's flag
/// (`docs/sql-stop-plan.md`, section 4): held rows are tried in some 80 ns each, where a look
/// for each cost a join of 3,000 with 3,000 some 2% on the laptop server (step 2's gate).
pub(in crate::sql) const LOOK_ROWS: u32 = 64;

/// The bytes a key is counted as taking for each place it holds.
const KEY_PLACE_BYTES: u64 = 8;

/// Where a step is in the rows it tries for the outer row in hand.
enum Cursor<'a> {
    Empty,
    /// The next of the held rows.
    Held(usize),
    /// The next of the places `next..end` of the held rows' key: the run of the outer row's
    /// key values (`docs/sql-new-reads-plan.md`, section 4).
    Run(usize, usize),
    /// The next of the rows a lookup kept for the outer row's values (section 6).
    Kept(std::rc::Rc<[Vec<Value>]>, usize),
    /// An open read, each row tried against the step's filter too.
    Stream(Stream<'a>),
}

/// A step's state for the statement.
struct State<'a> {
    width: usize,
    held: Held,
    /// The table's length, read once a statement where a read of ids needs it.
    length: Option<u64>,
    cursor: Cursor<'a>,
    /// A lookup's rows kept by its values (`docs/sql-new-reads-plan.md`, section 6).
    lookups: Lookups,
}

/// The rows a lookup gave after its own filter, kept by the bytes of its values
/// (`docs/sql-new-reads-plan.md`, section 6): for up to `KEPT_LOOKUPS` keys, none dropped,
/// and for the last key; and those of the lookup in hand, gathered as they are read, kept
/// only once it gives its last row.
#[derive(Default)]
struct Lookups {
    kept: std::collections::BTreeMap<Vec<u8>, KeptRows>,
    /// The last key, its rows and their bytes.
    last: Option<(Vec<u8>, KeptRows, u64)>,
    gathering: Option<Gathering>,
}

/// The rows a lookup kept for a key, shared with the cursors that give them.
type KeptRows = std::rc::Rc<[Vec<Value>]>;

/// The rows of the lookup in hand, its key's, gathered, and their bytes.
struct Gathering {
    key: Vec<u8>,
    rows: Vec<Vec<Value>>,
    bytes: u64,
}

/// A place in the loops: a step tried for the outer row in hand, or a group's row of
/// NULLs, given once.
#[derive(Clone, Copy)]
struct Frame {
    at: usize,
    fill: Option<usize>,
    done: bool,
}

/// Where the loops' frames start ([`Loops::frames`]).
#[derive(Clone, Copy, PartialEq, Eq)]
enum Start {
    /// At the first step, opened by its access.
    First,
    /// At the first step, its cursor the one row of a subquery in hand: the rows gathered for a
    /// batch stay gathered when it is done.
    Row,
    /// At the batch gathered, and nothing else.
    Gathered,
}

struct Loops<'a, C: Connector> {
    tx: &'a Tx<C>,
    steps: Vec<View<'a>>,
    fills: &'a [Fill],
    env: Env<'a>,
    factor: Factor,
    /// The bytes the held tables may still take.
    left: u64,
    states: Vec<State<'a>>,
    /// For each group, whether a combination has matched since an outer row reached it.
    matched: Vec<bool>,
    /// The group whose first step each step is.
    starting: Vec<Option<usize>>,
    /// The groups whose last step each step is, the inner first.
    ending: Vec<Vec<usize>>,
    /// The joined row.
    row: Vec<Value>,
    /// The most rows the first step reads before the loops give up, where given, and how
    /// many it has read (`docs/sql-ordered-reads-plan.md`, section 6).
    first: u64,
    read: u64,
    /// Whether the loops gave up at the first step's budget.
    gave_up: bool,
    /// How many rows the steps have tried, for [`LOOK_ROWS`].
    tried: u32,
    /// The lookup read a batch at a time, where the plan batches one
    /// (`docs/sql-new-reads-plan.md`, section 7). Boxed: the loops sit under a subquery's run
    /// at every level.
    batch: Option<Box<Batch>>,
}

/// A lookup's outer rows read a batch at a time (`docs/sql-new-reads-plan.md`, section 7): the
/// joined rows that reached its step gathered ahead of it, then each one's outcome made, every
/// id of the batch read once in row id order, and each row served in the order it came, its
/// own rows given from those read.
#[derive(Default)]
struct Batch {
    /// The batched step.
    step: usize,
    /// The joined rows gathered, as each stood when it reached the step.
    gathered: Vec<Vec<Value>>,
    /// Each row gathered with its outcome, to be served in order.
    made: std::collections::VecDeque<(Vec<Value>, Outcome)>,
    /// The rows of the batch's ids, each read once.
    rows: std::collections::HashMap<u64, Vec<Value>>,
    /// How many rows a batch gathers before it is made: `BATCH_FIRST` (no more than
    /// [`batch_rows`]), doubling.
    size: usize,
    /// Whether its rows are being served, the loops' frames below them `depth` deep.
    draining: bool,
    depth: usize,
    /// The bytes it counts against the budget, given back once it is served.
    bytes: u64,
    /// An error met ahead of a row of the batch, raised once the rows before it are served.
    error: Option<Error>,
}

/// What a row of a batch gives at the batched step.
enum Outcome {
    /// Its group's `before` not passed: its NULLs, and no lookup.
    Fill,
    /// No range: no row.
    Nothing,
    /// Its ranges come to a scan.
    Scan,
    /// Its ranges' ids, sorted.
    Ids(Vec<u64>),
}

/// The step of `steps` read a batch at a time (`docs/sql-new-reads-plan.md`, section 7): the
/// lookup the plan batches, not read alone, and none under the tests' one-row budget.
fn batched_step(steps: &[View<'_>]) -> Option<usize> {
    #[cfg(test)]
    if super::order::budget::one_row() {
        return None;
    }
    (steps.iter()).position(|s| match s.read {
        Reading::Lookup { index, looking, .. } => {
            looking.batch
                && !s.in_order
                && (s.fetch.as_ref()).is_some_and(|f| f.alone(index).is_none())
        }
        Reading::Held { .. } => false,
    })
}

impl<'a, C: Connector> Loops<'a, C> {
    fn new(
        tx: &'a Tx<C>,
        steps: Vec<View<'a>>,
        fills: &'a [Fill],
        env: Env<'a>,
        factor: Factor,
        budget: u64,
        first: u64,
    ) -> Self {
        let states: Vec<State<'a>> = steps
            .iter()
            .map(|s| State {
                width: s.source.columns().len(),
                held: Held::Unread,
                length: None,
                cursor: Cursor::Empty,
                lookups: Lookups::default(),
            })
            .collect();
        let mut starting = vec![None; steps.len()];
        let mut ending: Vec<Vec<usize>> = vec![Vec::new(); steps.len()];
        for (g, fill) in fills.iter().enumerate() {
            starting[fill.first] = Some(g);
            ending[fill.last].push(g);
        }
        for list in &mut ending {
            list.sort_by_key(|&g| fills[g].last - fills[g].first);
        }
        let width = states.iter().map(|s| s.width).sum();
        let batch = batched_step(&steps).map(|step| {
            Box::new(Batch {
                step,
                size: BATCH_FIRST.min(batch_rows()),
                ..Batch::default()
            })
        });
        Self {
            tx,
            steps,
            fills,
            env,
            factor,
            left: budget,
            states,
            matched: vec![false; fills.len()],
            starting,
            ending,
            row: vec![Value::Null; width],
            first,
            read: 0,
            gave_up: false,
            tried: 0,
            batch,
        }
    }

    /// The loops' rows, each given to `each`. Where a lookup is batched, an error met ahead of
    /// the batched step while rows are gathered waits until the rows before it are served
    /// (`docs/sql-new-reads-plan.md`, section 7): the loops end there, and each row gathered
    /// is served first.
    fn run(
        &mut self,
        each: &mut impl FnMut(Vec<Value>) -> Result<ControlFlow<()>, Error>,
    ) -> Result<(), Error> {
        let done = match self.steps[0].source {
            Source::Derived(derived) => self.passed(derived, each),
            _ => self.frames(each, Start::First).map(drop),
        };
        match done {
            Err(err) if self.defers() => {
                self.batch.as_mut().expect("a batch").error = Some(err);
                self.frames(each, Start::Gathered).map(drop)
            }
            done => done,
        }
    }

    /// The loops over the rows of `derived`, the first step's, entered once for each as it is
    /// given (`docs/sql-from-rows-plan.md`, section 3), and stopping it where `each` stops them.
    /// The rows gathered for a batch stay gathered from one row to the next, and are served once
    /// the subquery ends; an error, its own or the loops', is [`Loops::run`]'s to keep until they
    /// are. Not inlined, and called above the frames a step is opened from, so that the
    /// subquery's run lies on as few as may be.
    #[inline(never)]
    fn passed(
        &mut self,
        derived: &'a Derived,
        each: &mut impl FnMut(Vec<Value>) -> Result<ControlFlow<()>, Error>,
    ) -> Result<(), Error> {
        debug_assert!(
            self.starting[0].is_none(),
            "the side an outer join keeps is read before its group"
        );
        debug_assert!(self.first == u64::MAX, "a budget of a table's rows");
        let subqueries = self.env.subqueries;
        let mut flow = ControlFlow::Continue(());
        subqueries.derived_each(derived, &mut |row| {
            self.states[0].cursor = Cursor::Stream(Stream::One(Some(row)));
            flow = self.frames(each, Start::Row)?;
            Ok(flow)
        })?;
        match flow.is_continue() && self.gathered() {
            true => self.frames(each, Start::Gathered).map(drop),
            false => Ok(()),
        }
    }

    /// The loops' frames, from `start`: whether `each` stopped them, or the first step's budget.
    fn frames(
        &mut self,
        each: &mut impl FnMut(Vec<Value>) -> Result<ControlFlow<()>, Error>,
        start: Start,
    ) -> Result<ControlFlow<()>, Error> {
        let n = self.steps.len();
        let mut frames: Vec<Frame> = Vec::with_capacity(n);
        match start {
            Start::First => self.enter(0, &mut frames)?,
            Start::Row => frames.push(Frame {
                at: 0,
                fill: None,
                done: false,
            }),
            Start::Gathered => self.start_batch(0)?,
        }
        loop {
            // A batch's row served whole, its frames back at the depth it started at.
            if self.serving_at(frames.len()) {
                self.serve_next(&mut frames)?;
                continue;
            }
            let Some(&frame) = frames.last() else {
                if start == Start::Row || !self.gathered() {
                    return Ok(ControlFlow::Continue(()));
                }
                self.start_batch(0)?;
                continue;
            };
            let next = match frame.fill {
                Some(g) => {
                    if frame.done {
                        frames.pop();
                        continue;
                    }
                    frames.last_mut().expect("the frame in hand").done = true;
                    self.nulls(g);
                    if !self.after_nulls(g)? {
                        continue;
                    }
                    self.fills[g].last + 1
                }
                None => {
                    if !self.next_at(frame.at)? {
                        if self.gave_up {
                            return Ok(ControlFlow::Break(()));
                        }
                        frames.pop();
                        if let Some(g) = self.starting[frame.at]
                            && !self.matched[g]
                        {
                            frames.push(Frame {
                                at: frame.at,
                                fill: Some(g),
                                done: false,
                            });
                        }
                        continue;
                    }
                    frame.at + 1
                }
            };
            if next == n {
                if each(self.row.clone())?.is_break() {
                    return Ok(ControlFlow::Break(()));
                }
            } else if self.gathers(next) {
                self.gather_outer(frames.len())?;
            } else {
                self.enter(next, &mut frames)?;
            }
        }
    }

    /// Whether an error met now waits for the batch's rows gathered before it.
    fn defers(&self) -> bool {
        (self.batch.as_ref()).is_some_and(|b| !b.draining && !b.gathered.is_empty())
    }

    /// Whether the batch's rows are served and the one in hand is done: the frames `depth` deep.
    fn serving_at(&self, depth: usize) -> bool {
        (self.batch.as_ref()).is_some_and(|b| b.draining && b.depth == depth)
    }

    /// Whether rows are gathered for the batch, not yet made.
    fn gathered(&self) -> bool {
        (self.batch.as_ref()).is_some_and(|b| !b.gathered.is_empty())
    }

    /// Whether the joined row in hand, reaching step `q`, is gathered for its batch.
    fn gathers(&self, q: usize) -> bool {
        (self.batch.as_ref()).is_some_and(|b| b.step == q && !b.draining)
    }

    /// The joined row in hand gathered for the batch, its bytes counted against the budget; the
    /// batch made and served where it is full or past the budget, the frames `depth` deep. Not
    /// inlined.
    #[inline(never)]
    fn gather_outer(&mut self, depth: usize) -> Result<(), Error> {
        let bytes = held_bytes(&self.row);
        let fits = bytes <= self.left;
        if fits {
            self.left -= bytes;
        }
        let batch = self.batch.as_mut().expect("a batch");
        if fits {
            batch.bytes += bytes;
        }
        batch.gathered.push(self.row.clone());
        if !fits || batch.gathered.len() >= batch.size {
            self.start_batch(depth)?;
        }
        Ok(())
    }

    /// The batch gathered made and its rows served from here, the frames `depth` deep.
    fn start_batch(&mut self, depth: usize) -> Result<(), Error> {
        self.make_batch()?;
        let batch = self.batch.as_mut().expect("a batch");
        batch.draining = true;
        batch.depth = depth;
        Ok(())
    }

    /// Each row gathered given its outcome, in order, the first that fails ending the batch, its
    /// error raised once the rows before it are served (before any met ahead of the batch); then
    /// every id of the batch read once, in row id order, by id or by a walk as [`by_id`] says,
    /// as many of their rows kept as the budget holds. The next batch twice as large, up to
    /// [`batch_rows`] (`BATCH_ROWS`, or a test's), while this one's ids were fewer than
    /// `BATCH_IDS`. Not inlined.
    #[inline(never)]
    fn make_batch(&mut self) -> Result<(), Error> {
        let mut batch = self.batch.take().expect("a batch");
        let q = batch.step;
        let gathered = std::mem::take(&mut batch.gathered);
        for row in gathered {
            self.row.clone_from(&row);
            match self.outcome(q) {
                Ok(outcome) => batch.made.push_back((row, outcome)),
                Err(err) => {
                    batch.error = Some(err);
                    break;
                }
            }
        }
        let mut ids: Vec<u64> = (batch.made.iter())
            .flat_map(|(_, outcome)| match outcome {
                Outcome::Ids(ids) => ids.as_slice(),
                _ => &[],
            })
            .copied()
            .collect();
        ids.sort_unstable();
        ids.dedup();
        if !ids.is_empty() {
            let (Source::Table(table, _), Reading::Lookup { index, .. }) =
                (self.steps[q].source, self.steps[q].read)
            else {
                unreachable!("a batched lookup of a table");
            };
            let mut span = Span::default();
            for &id in &ids {
                span.take(id);
            }
            let mut stream = self.sorted(q, table, index, ids.clone(), span)?;
            let mut bytes = 0u64;
            for &id in &ids {
                let Some(values) = stream.next(self.tx)? else {
                    break;
                };
                let more = held_bytes(&values);
                if bytes + more > self.left {
                    break;
                }
                bytes += more;
                batch.rows.insert(id, values);
            }
            self.left -= bytes;
            batch.bytes += bytes;
        }
        if ids.len() < BATCH_IDS {
            batch.size = (batch.size * 2).min(batch_rows());
        }
        self.batch = Some(batch);
        Ok(())
    }

    /// What the joined row in hand gives at step `q`, a batched lookup: its group's NULLs where
    /// its `before` does not pass; else its values known from the row, its ranges, and their
    /// ids, sorted. Not inlined: its values may run a correlated subquery.
    #[inline(never)]
    fn outcome(&mut self, q: usize) -> Result<Outcome, Error> {
        let (source, read): (&'a Source, &'a Reading) = (self.steps[q].source, self.steps[q].read);
        let (
            Source::Table(table, _),
            Reading::Lookup {
                index,
                values,
                joining,
                ..
            },
        ) = (source, read)
        else {
            unreachable!("a batched lookup of a table");
        };
        if let Some(g) = self.starting[q]
            && !keeps(self.fills[g].before.as_ref(), &self.row, &self.env)?
        {
            return Ok(Outcome::Fill);
        }
        let known = match values.iter().any(Template::is_known) {
            true => self.known(values, joining.as_ref())?,
            false => Vec::new(),
        };
        let ix = (table.indexes())
            .find(|ix| ix.name() == index)
            .expect("the plan's index is the table's");
        let (tx, env) = (self.tx, self.env);
        let mut length = || Ok(tx.index_len(table, index)?);
        match ranges_for(
            ix,
            table.columns(),
            values,
            &self.row,
            &env,
            &mut length,
            &known,
        )? {
            Made::Nothing => Ok(Outcome::Nothing),
            Made::Scan => Ok(Outcome::Scan),
            Made::Ranges(ranges) => {
                let mut ids = Vec::new();
                for range in &ranges {
                    let (from, to) = bounds(range);
                    for id in tx.index_range(table, index, from, to)? {
                        ids.push(id?);
                    }
                }
                ids.sort_unstable();
                Ok(Outcome::Ids(ids))
            }
        }
    }

    /// The batch's next row served: the joined row as it was gathered, its group's flag cleared,
    /// and its step's frame pushed with its rows (those read for the batch, where every one of
    /// them was kept, else its own ids read as any lookup's are), its scan or its NULLs; or, the
    /// batch served, its bytes given back and the error met ahead of it raised. Not inlined.
    #[inline(never)]
    fn serve_next(&mut self, frames: &mut Vec<Frame>) -> Result<(), Error> {
        let mut batch = self.batch.take().expect("a batch");
        let Some((row, outcome)) = batch.made.pop_front() else {
            batch.draining = false;
            self.left += std::mem::take(&mut batch.bytes);
            batch.rows.clear();
            let error = batch.error.take();
            self.batch = Some(batch);
            return match error {
                Some(err) => Err(err),
                None => Ok(()),
            };
        };
        let q = batch.step;
        let served: Option<Vec<Vec<Value>>> = match &outcome {
            Outcome::Ids(ids) => (ids.iter()).map(|id| batch.rows.get(id).cloned()).collect(),
            _ => None,
        };
        self.batch = Some(batch);
        self.row = row;
        if let Some(g) = self.starting[q] {
            self.matched[g] = false;
            if let Outcome::Fill = outcome {
                frames.push(Frame {
                    at: q,
                    fill: Some(g),
                    done: false,
                });
                return Ok(());
            }
        }
        let (source, read): (&'a Source, &'a Reading) = (self.steps[q].source, self.steps[q].read);
        let (
            Source::Table(table, _),
            Reading::Lookup {
                index,
                filter,
                looking,
                ..
            },
        ) = (source, read)
        else {
            unreachable!("a batched lookup of a table");
        };
        let cursor = match (outcome, served) {
            (Outcome::Fill, _) => unreachable!("NULLs only where a group starts at the step"),
            (Outcome::Nothing, _) => Cursor::Empty,
            (Outcome::Scan, _) if looking.scan_held => self.scan_held(q, filter.as_ref())?,
            (Outcome::Scan, _) => Cursor::Stream(self.scan_of(q)?),
            (Outcome::Ids(_), Some(rows)) => Cursor::Stream(self.made_whole(rows)),
            // Not every row of the batch kept: its own ids, gathered when the batch was made,
            // read as any lookup's are (a batched lookup is never read alone).
            (Outcome::Ids(ids), None) => {
                debug_assert!(self.fetch(q).alone(index).is_none(), "a batch read alone");
                let mut span = Span::default();
                for &id in &ids {
                    span.take(id);
                }
                Cursor::Stream(self.sorted(q, table, index, ids, span)?)
            }
        };
        self.states[q].cursor = cursor;
        frames.push(Frame {
            at: q,
            fill: None,
            done: false,
        });
        Ok(())
    }

    /// An outer row reaches step `q`: its group's flag cleared and the conjuncts before
    /// it evaluated, then its cursor opened; or, if they do not pass, its group's NULLs.
    fn enter(&mut self, q: usize, frames: &mut Vec<Frame>) -> Result<(), Error> {
        if let Some(g) = self.starting[q] {
            self.matched[g] = false;
            if !keeps(self.fills[g].before.as_ref(), &self.row, &self.env)? {
                frames.push(Frame {
                    at: q,
                    fill: Some(g),
                    done: false,
                });
                return Ok(());
            }
        }
        // A keyed hold's probe from here, not from `cursor`'s frame: its values may run a
        // correlated subquery, under which every level of the loops sits.
        let cursor = match self.steps[q].read {
            Reading::Held {
                access,
                filter,
                joining: Some(joining),
                keyed: Some(keyed),
            } if q > 0 => self.keyed(q, access, filter.as_ref(), keyed, joining)?,
            // A lookup's values known from the outer row, likewise evaluated here
            // (`docs/sql-new-reads-plan.md`, section 5).
            Reading::Lookup {
                values, joining, ..
            } if values.iter().any(Template::is_known) => {
                let known = self.known(values, joining.as_ref())?;
                self.cursor(q, &known)?
            }
            _ => self.cursor(q, &[])?,
        };
        self.states[q].cursor = cursor;
        frames.push(Frame {
            at: q,
            fill: None,
            done: false,
        });
        Ok(())
    }

    /// The cursor of step `q`, held and keyed by `keyed`: read and held at the first outer
    /// row, then probed, or, read again past the budget, opened by `access`. Not inlined.
    #[inline(never)]
    fn keyed(
        &mut self,
        q: usize,
        access: &'a Access,
        filter: Option<&'a Bound>,
        keyed: &'a Keyed,
        joining: &'a Bound,
    ) -> Result<Cursor<'a>, Error> {
        if let Held::Unread = self.states[q].held {
            self.hold(q, access, filter)?;
        }
        match self.states[q].held {
            Held::Rows(..) => self.probe(q, keyed, joining),
            _ => Ok(Cursor::Stream(self.open(q, access)?)),
        }
    }

    /// The values known from the outer row of `values`, a lookup's templates, for the joined
    /// row in hand, from `joining`, its step's ([`index::known_values`]). Not inlined.
    #[inline(never)]
    fn known(
        &self,
        values: &'a [Template],
        joining: Option<&'a Bound>,
    ) -> Result<Vec<Option<Value>>, Error> {
        crate::sql::plan::index::known_values(values, &self.row, &self.env, joining)
    }

    /// The cursor of step `q` for the outer row in hand, a lookup's values known from it
    /// `known`.
    fn cursor(&mut self, q: usize, known: &[Option<Value>]) -> Result<Cursor<'a>, Error> {
        let (read, source): (&'a Reading, &'a Source) = (self.steps[q].read, self.steps[q].source);
        match read {
            Reading::Held {
                access,
                filter,
                joining,
                keyed,
            } => {
                if q == 0 {
                    return Ok(Cursor::Stream(self.open(q, access)?));
                }
                if let Held::Unread = self.states[q].held {
                    self.hold(q, access, filter.as_ref())?;
                }
                match (&self.states[q].held, keyed, joining) {
                    (Held::Rows(..), Some(keyed), Some(joining)) => self.probe(q, keyed, joining),
                    (Held::Rows(..), _, _) => Ok(Cursor::Held(0)),
                    _ => Ok(Cursor::Stream(self.open(q, access)?)),
                }
            }
            Reading::Lookup {
                index,
                values,
                ids,
                filter,
                joining,
                looking,
            } => {
                let Source::Table(table, _) = source else {
                    unreachable!("a system table has no index");
                };
                let ix = (table.indexes())
                    .find(|ix| ix.name() == index)
                    .expect("the plan's index is the table's");
                // Kept by its values: their rows if kept, else gathered as they are read
                // (`docs/sql-new-reads-plan.md`, section 6).
                if looking.kept || looking.last {
                    let key = lookup_key(values, &self.row, known);
                    if let Some(key) = key {
                        if let Some(rows) = self.kept_rows(q, &key) {
                            note::kept_lookup();
                            return Ok(Cursor::Kept(rows, 0));
                        }
                        if let Some(gathering) = self.states[q].lookups.gathering.take() {
                            self.left += gathering.bytes;
                        }
                        self.states[q].lookups.gathering = Some(Gathering {
                            key,
                            rows: Vec::new(),
                            bytes: 0,
                        });
                    }
                }
                let tx = self.tx;
                let mut length = || Ok(tx.index_len(table, index)?);
                let env = self.env;
                let (columns, row) = (table.columns(), &self.row);
                debug_assert!(
                    joining.is_none() || known.len() == values.len() || known.is_empty(),
                    "a value known for each template"
                );
                match ranges_for(ix, columns, values, row, &env, &mut length, known)? {
                    Made::Nothing => Ok(Cursor::Empty),
                    Made::Scan if looking.scan_held => {
                        let cursor = self.scan_held(q, filter.as_ref())?;
                        // Its table held whole: gathered for its values' key, its rows would
                        // be held twice, their bytes counted twice against the budget.
                        if let Cursor::Held(_) = cursor
                            && let Some(gathering) = self.states[q].lookups.gathering.take()
                        {
                            self.left += gathering.bytes;
                        }
                        Ok(cursor)
                    }
                    Made::Scan => {
                        debug_assert!(!self.steps[q].in_order, "a chain's lookup made a scan");
                        Ok(Cursor::Stream(self.scan_of(q)?))
                    }
                    Made::Ranges(ranges) => {
                        let backward = *ids == Ids::InReverseOrder;
                        let stream = self.looked_up(q, table, index, ranges, backward)?;
                        Ok(Cursor::Stream(stream))
                    }
                }
            }
        }
    }

    /// The rows of a lookup's `ranges` of `index` of step `q`'s `table`: in that index's
    /// order, backwards where `backward`, for a link of a chain read so
    /// (`docs/sql-ordered-reads-plan.md`, section 7); else sorted. Not inlined, as
    /// [`Loops::in_order`] is not.
    #[inline(never)]
    fn looked_up(
        &mut self,
        q: usize,
        table: &'a Table,
        index: &'a str,
        ranges: Vec<Range>,
        backward: bool,
    ) -> Result<Stream<'a>, Error> {
        if self.steps[q].in_order {
            return Ok(Stream::InOrder(Box::new(InOrder {
                fetch: self.fetch(q),
                index,
                ranges: std::borrow::Cow::Owned(ranges),
                backward,
                at: 0,
                ids: None,
            })));
        }
        self.ids(q, table, index, &ranges)
    }

    /// Reads step `q` once and holds the rows its filter keeps, or, past the budget,
    /// drops them and reads it again for each outer row.
    fn hold(
        &mut self,
        q: usize,
        access: &'a Access,
        filter: Option<&crate::sql::expr::Bound>,
    ) -> Result<(), Error> {
        let stream = self.open(q, access)?;
        self.hold_stream(q, stream, filter)
    }

    /// The rows step `q`, a lookup whose ranges came to a scan, offers the outer row in
    /// hand (`docs/sql-new-reads-plan.md`, section 5): its table held once, by a scan, the
    /// rows its own `filter` keeps, and tried for this outer row and every later one that
    /// scans; past the budget, walked for each, as before the plan. Not inlined, as
    /// [`Loops::probe`] is not.
    #[inline(never)]
    fn scan_held(&mut self, q: usize, filter: Option<&'a Bound>) -> Result<Cursor<'a>, Error> {
        if let Held::Unread = self.states[q].held {
            let stream = self.scan_of(q)?;
            self.hold_stream(q, stream, filter)?;
        }
        match self.states[q].held {
            Held::Rows(..) => Ok(Cursor::Held(0)),
            _ => Ok(Cursor::Stream(self.scan_of(q)?)),
        }
    }

    /// Holds the rows of `stream`, step `q`'s, that `filter` keeps, or, past the budget,
    /// drops them and marks the step read again for each outer row.
    fn hold_stream(
        &mut self,
        q: usize,
        mut stream: Stream<'a>,
        filter: Option<&crate::sql::expr::Bound>,
    ) -> Result<(), Error> {
        let mut rows = Vec::new();
        let mut bytes = 0u64;
        while let Some(values) = stream.next(self.tx)? {
            self.place(q, values);
            if keeps(filter, &self.row, &self.env)? {
                let row = self.held_row(q);
                bytes += held_bytes(&row);
                if bytes > self.left {
                    self.states[q].held = Held::Again;
                    return Ok(());
                }
                rows.push(row);
            }
        }
        self.left -= bytes;
        self.states[q].held = Held::Rows(rows, Key::Unmade);
        Ok(())
    }

    /// The rows step `q`'s held rows offer the outer row in hand through `keyed`, whose
    /// values are operands of `joining`'s equalities (`docs/sql-new-reads-plan.md`, section
    /// 4): the key made at the first probe, within the budget of bytes, and then the run of
    /// the outer row's key values, found by a binary search. A NULL value matches nothing. A
    /// value that fails to evaluate, or a key not made, tries every held row, so that
    /// `joining` fails only where a row reaches it, as with no key; an error of the store or
    /// the transaction (`Error::Db`, a correlated subquery's read) is raised. Not inlined: a frame of
    /// its own, under a subquery's run at every level.
    #[inline(never)]
    fn probe(
        &mut self,
        q: usize,
        keyed: &'a Keyed,
        joining: &'a Bound,
    ) -> Result<Cursor<'a>, Error> {
        let collations = self.env.collations;
        if let Held::Rows(rows, key @ Key::Unmade) = &mut self.states[q].held {
            let bytes = KEY_PLACE_BYTES * rows.len() as u64;
            *key = match bytes > self.left {
                true => {
                    note::key_dropped();
                    Key::Dropped
                }
                false => {
                    self.left -= bytes;
                    let held = self.steps[q].fetch.as_ref().and_then(Fetch::columns);
                    made_key(keyed, rows, collations, held)
                }
            };
        }
        let mut values = Vec::with_capacity(keyed.parts.len());
        for part in &keyed.parts {
            match eval(part.value(joining), &self.row, &self.env) {
                Ok(value) if value.is_null() => return Ok(Cursor::Empty),
                Ok(value) => values.push(value.into_owned()),
                // What the store or the transaction returned is no value that fails: raised.
                Err(e) if matches!(*e, Error::Db(_)) => return Err(*e),
                Err(_) => return Ok(Cursor::Held(0)),
            }
        }
        let Held::Rows(rows, Key::Made(places)) = &self.states[q].held else {
            return Ok(Cursor::Held(0));
        };
        let Some(&first) = places.first() else {
            return Ok(Cursor::Empty);
        };
        let held = self.steps[q].fetch.as_ref().and_then(Fetch::columns);
        let at = |column: usize| held_at(held, column);
        // A value of another type than the key's: every held row tried.
        let comparable = (keyed.parts.iter().zip(&values)).all(|(part, value)| {
            let held = &rows[first][at(part.column)];
            (collations.compare(part.collation.as_deref(), held, value)).is_some()
        });
        if !comparable {
            return Ok(Cursor::Held(0));
        }
        let order = |place: &usize| {
            let row = &rows[*place];
            (keyed.parts.iter().zip(&values))
                .map(|(part, value)| {
                    collations
                        .compare(part.collation.as_deref(), &row[at(part.column)], value)
                        .expect("values of the key's types")
                })
                .find(|o| o.is_ne())
                .unwrap_or(std::cmp::Ordering::Equal)
        };
        let from = places.partition_point(|p| order(p).is_lt());
        let to = places.partition_point(|p| !order(p).is_gt());
        Ok(Cursor::Run(from, to))
    }

    /// An open read of step `q` by `access`: in its index's order where the step is read
    /// so, and an index read whole whose order is not wanted a scan.
    fn open(&mut self, q: usize, access: &'a Access) -> Result<Stream<'a>, Error> {
        let tx = self.tx;
        let source: &'a Source = self.steps[q].source;
        match (source, access) {
            (
                Source::Table(table, _),
                Access::Index {
                    ids: Ids::InIndexOrder | Ids::InReverseOrder,
                    ..
                },
            ) => self.in_order(q, table, access),
            (
                Source::Table(table, _),
                Access::Made {
                    ids: Ids::InIndexOrder | Ids::InReverseOrder,
                    ..
                },
            ) => self.made_in_order(q, table, access),
            (Source::Table(..), Access::Scan) => self.scan_of(q),
            (Source::System(system, _), Access::Scan) => {
                let schemas = names::schemas(tx, *system)?;
                Ok(self.made_whole(system.rows(&schemas)))
            }
            // A later step's: its rows, made at most once a statement, read again from those
            // kept. The first step's are given by `passed`.
            (Source::Derived(derived), Access::Scan) => {
                let rows = self.env.subqueries.derived(derived)?;
                Ok(self.made_whole(Vec::clone(&rows)))
            }
            (Source::Table(table, _), Access::Index { index, ranges, .. }) => {
                self.ids(q, table, index, ranges)
            }
            // Several indexes' ids met or joined, or one's past its first column
            // (`docs/sql-new-reads-plan.md`, sections 11 and 12), handed on whole.
            (Source::Table(table, _), Access::Merged(_) | Access::Skipped(_)) => {
                self.in_place(q, table, access)
            }
            // Made when the read opens: of the joined row as it stands, and of the run.
            (Source::Table(table, _), Access::Made { index, values, .. }) => {
                let env = self.env;
                match made(tx, table, index, values, &self.row, &env)? {
                    Made::Nothing => Ok(Stream::Empty),
                    Made::Scan => Ok(self.scan_of(q)?),
                    Made::Ranges(ranges) => self.ids(q, table, index, &ranges),
                }
            }
            (
                Source::System(..) | Source::Derived(_),
                Access::Index { .. } | Access::Made { .. } | Access::Merged(_) | Access::Skipped(_),
            ) => {
                unreachable!("a system table and a subquery in FROM have no index")
            }
        }
    }

    /// The read of `access` of step `q`'s `table` in place of one index's
    /// (`docs/sql-new-reads-plan.md`, sections 11 and 12): several indexes' ids met or joined;
    /// or one's past its first column, past its budget a scan, every conjunct in the filter.
    /// Not inlined, so that the frame of [`Loops::open`], under a subquery's run at every
    /// level, holds none of their ids.
    #[inline(never)]
    fn in_place(
        &mut self,
        q: usize,
        table: &'a Table,
        access: &'a Access,
    ) -> Result<Stream<'a>, Error> {
        let tx = self.tx;
        match access {
            Access::Merged(merged) => {
                let (ids, span) = super::merged_ids(tx, table, merged)?;
                self.sorted(q, table, &merged.parts[0].index, ids, span)
            }
            Access::Skipped(skipped) => match super::skipped_ids(tx, table, skipped)? {
                Some((ids, span)) => self.sorted(q, table, &skipped.index, ids, span),
                None => Ok(self.scan_of(q)?),
            },
            _ => unreachable!("a read in place of one index's"),
        }
    }

    /// The read of `access`, an index's in its order, of step `q`'s `table`: in that order
    /// where the step is read so (`docs/sql-ordered-reads-plan.md`, section 4); else, the
    /// same loops sorted (section 6), a scan for an index read whole, or its ranges' ids
    /// sorted. Not inlined, so that the frame of [`Loops::open`], under a subquery's run at
    /// every level, does not hold it.
    #[inline(never)]
    fn in_order(
        &mut self,
        q: usize,
        table: &'a Table,
        access: &'a Access,
    ) -> Result<Stream<'a>, Error> {
        let Access::Index {
            index, ranges, ids, ..
        } = access
        else {
            unreachable!("an index's read");
        };
        if self.steps[q].in_order {
            return Ok(Stream::InOrder(Box::new(InOrder {
                fetch: self.fetch(q),
                index,
                ranges: std::borrow::Cow::Borrowed(ranges),
                backward: *ids == Ids::InReverseOrder,
                at: 0,
                ids: None,
            })));
        }
        if is_whole(ranges) {
            return self.scan_of(q);
        }
        self.ids(q, table, index, ranges)
    }

    /// The read of `access`, a made read's in its index's order, of step `q`'s `table`
    /// (`docs/sql-ordered-reads-plan.md`, section 9): its ranges made for the outer row in
    /// hand, then read in that order where the step is read so, else sorted. The plan reads a
    /// first step so only where its walk never makes a scan. Not inlined, as
    /// [`Loops::in_order`] is not.
    #[inline(never)]
    fn made_in_order(
        &mut self,
        q: usize,
        table: &'a Table,
        access: &'a Access,
    ) -> Result<Stream<'a>, Error> {
        let Access::Made {
            index, values, ids, ..
        } = access
        else {
            unreachable!("a made read");
        };
        let env = self.env;
        match made(self.tx, table, index, values, &self.row, &env)? {
            Made::Nothing => Ok(Stream::Empty),
            Made::Scan => {
                debug_assert!(!self.steps[q].in_order, "a made read in order made a scan");
                Ok(self.scan_of(q)?)
            }
            Made::Ranges(ranges) if self.steps[q].in_order => {
                Ok(Stream::InOrder(Box::new(InOrder {
                    fetch: self.fetch(q),
                    index,
                    ranges: std::borrow::Cow::Owned(ranges),
                    backward: *ids == Ids::InReverseOrder,
                    at: 0,
                    ids: None,
                })))
            }
            Made::Ranges(ranges) => self.ids(q, table, index, &ranges),
        }
    }

    /// The rows of the ranges of `index` of step `q`'s table: their ids gathered and
    /// sorted, then read each by its id or by a walk, as [`by_id`] says of the walk they
    /// would make ([`Span`]) and the factor of the table's length, read once a statement:
    /// in row id order either way (`docs/sql-heuristics-plan.md`, section 3 and gate 1's
    /// decision 9).
    fn ids(
        &mut self,
        q: usize,
        table: &'a Table,
        index: &str,
        ranges: &[Range],
    ) -> Result<Stream<'a>, Error> {
        let tx = self.tx;
        if let Some(alone) = self.fetch(q).alone(index) {
            return self.alone(q, alone, ranges);
        }
        let mut ids = Vec::new();
        let mut span = Span::default();
        for range in ranges {
            let from = range.from.as_ref().map(Vec::as_slice);
            let to = range.to.as_ref().map(Vec::as_slice);
            for id in tx.index_range(table, index, from, to)? {
                let id = id?;
                span.take(id);
                ids.push(id);
            }
        }
        self.sorted(q, table, index, ids, span)
    }

    /// The rows of `ids` of step `q`'s table, gathered through `index`, `span` their span:
    /// sorted, then read each by its id or by a walk, as [`by_id`] says.
    fn sorted(
        &mut self,
        q: usize,
        table: &'a Table,
        index: &str,
        mut ids: Vec<u64>,
        span: Span,
    ) -> Result<Stream<'a>, Error> {
        let tx = self.tx;
        if ids.is_empty() {
            return Ok(Stream::Empty);
        }
        let length = match self.states[q].length {
            Some(length) => length,
            None => {
                let length = tx.index_len(table, index)?;
                self.states[q].length = Some(length);
                length
            }
        };
        let factor = self.factor.at(length);
        let by_id = by_id(ids.len() as u64, span.walked(length, factor), factor);
        // Sorted whichever read: a join's are `Ids::Sorted`, and `Any` reads in row id
        // order too (`docs/sql-heuristics-plan.md`, gate 1's decision 9).
        ids.sort_unstable();
        debug_assert!(
            ids.windows(2).all(|w| w[0] < w[1]),
            "the ranges of a plan overlap"
        );
        let fetch = self.fetch(q);
        if by_id {
            Ok(Stream::ById {
                fetch,
                ids: ids.into_iter(),
            })
        } else {
            let rows = fetch.rows(tx, ids[0])?;
            Ok(Stream::Walk {
                fetch,
                rows,
                ids: ids.into_iter(),
            })
        }
    }

    /// The rows of `ranges` of step `q`'s table's index read alone (`docs/sql-new-reads-plan.md`,
    /// section 14): every entry gathered and sorted by its id, each row made from its entry and
    /// its range ([`Fetch::entry_row`]), so that they come in row id order as rows read by id
    /// do. Not inlined, so that the frame of [`Loops::open`] does not hold them.
    #[inline(never)]
    fn alone(
        &mut self,
        q: usize,
        alone: &'a crate::sql::plan::Alone,
        ranges: &[Range],
    ) -> Result<Stream<'a>, Error> {
        let tx = self.tx;
        let fetch = self.fetch(q);
        let mut gathered: Vec<Entry> = Vec::new();
        let mut entries = Charge::new(&self.env);
        for (r, range) in ranges.iter().enumerate() {
            let (from, to) = bounds(range);
            for entry in tx.index_entries(fetch.table, &alone.index, from, to)? {
                let (id, first) = entry?;
                entries.take(|| size_of::<Entry>() as u64);
                gathered.push((id, first, r));
            }
        }
        gathered.sort_unstable_by_key(|(id, ..)| *id);
        let mut rows = Vec::with_capacity(gathered.len());
        let mut charge = Charge::new(&self.env);
        for (id, first, r) in gathered {
            // An entry's row is made from no block.
            if self.env.subqueries.stopped() {
                return super::stopped();
            }
            let row = fetch.entry_row(tx, alone, (id, first), &ranges[r])?;
            charge.take_row(&row);
            rows.push(row);
        }
        Ok(Stream::Made {
            rows: rows.into_iter(),
            _charge: charge,
        })
    }

    /// The stream of `rows`, their bytes counted among the statement's until it ends.
    fn made_whole(&self, rows: Vec<Vec<Value>>) -> Stream<'a> {
        let mut charge = Charge::new(&self.env);
        charge.take(|| rows.iter().map(|row| held_bytes(row)).sum());
        Stream::Made {
            rows: rows.into_iter(),
            _charge: charge,
        }
    }

    /// How step `q`'s table's rows are read.
    fn fetch(&self, q: usize) -> Fetch<'a> {
        (self.steps[q].fetch.clone()).expect("a table of the partition's step")
    }

    /// Every row of step `q`'s table, read as its block names it.
    fn scan_of(&self, q: usize) -> Result<Stream<'a>, Error> {
        Ok(Stream::Scan(self.fetch(q).rows(self.tx, 0)?))
    }

    /// Step `q`'s row in the joined row as it is held or kept: the columns read alone, where
    /// not every one (`docs/sql-new-reads-plan.md`, section 13).
    fn held_row(&self, q: usize) -> Vec<Value> {
        let (start, width) = (self.steps[q].start, self.states[q].width);
        match self.steps[q].fetch.as_ref().and_then(Fetch::columns) {
            None => self.row[start..start + width].to_vec(),
            Some(columns) => columns
                .iter()
                .map(|&p| self.row[start + p].clone())
                .collect(),
        }
    }

    /// Writes `values`, a row of step `q`'s as [`held_row`](Self::held_row) made it, at its
    /// columns' places in the joined row; the places of the others are never read.
    fn place_held(&mut self, q: usize, values: Vec<Value>) {
        let start = self.steps[q].start;
        match self.steps[q].fetch.as_ref().and_then(Fetch::columns) {
            None => self.place(q, values),
            Some(columns) => {
                for (value, &p) in values.into_iter().zip(columns) {
                    self.row[start + p] = value;
                }
            }
        }
    }

    /// Writes `values`, a row of step `q`'s source, at its start in the joined row.
    fn place(&mut self, q: usize, values: Vec<Value>) {
        let start = self.steps[q].start;
        for (slot, value) in self.row[start..].iter_mut().zip(values) {
            *slot = value;
        }
    }

    /// The next row of step `q` that its conjuncts keep, and that the groups ending at
    /// it keep, written into the joined row; `false` when it has no more, or, the first step
    /// at its budget, when the loops give up.
    fn next_at(&mut self, q: usize) -> Result<bool, Error> {
        let (filter, joining) = match self.steps[q].read {
            Reading::Held {
                filter, joining, ..
            }
            | Reading::Lookup {
                filter, joining, ..
            } => (filter.as_ref(), joining.as_ref()),
        };
        'rows: loop {
            self.tried = self.tried.wrapping_add(1);
            if self.tried.is_multiple_of(LOOK_ROWS) && self.env.subqueries.stopped() {
                return super::stopped();
            }
            if q == 0 {
                if self.read >= self.first {
                    self.gave_up = true;
                    return Ok(false);
                }
                self.read += 1;
            }
            let state = &mut self.states[q];
            let next = match &mut state.cursor {
                Cursor::Empty => None,
                Cursor::Held(next) => {
                    let Held::Rows(rows, _) = &state.held else {
                        unreachable!("a held cursor over held rows");
                    };
                    rows.get(*next).map(|row| {
                        *next += 1;
                        (row.clone(), true)
                    })
                }
                Cursor::Run(next, end) => {
                    let Held::Rows(rows, Key::Made(places)) = &state.held else {
                        unreachable!("a run of a held table's key");
                    };
                    (*next < *end).then(|| {
                        *next += 1;
                        (rows[places[*next - 1]].clone(), true)
                    })
                }
                Cursor::Kept(rows, next) => rows.get(*next).map(|row| {
                    *next += 1;
                    (row.clone(), true)
                }),
                Cursor::Stream(stream) => stream.next(self.tx)?.map(|values| (values, false)),
            };
            let Some((values, filtered)) = next else {
                self.lookup_ended(q);
                return Ok(false);
            };
            // A held or kept row holds the columns read alone.
            match filtered {
                true => self.place_held(q, values),
                false => self.place(q, values),
            }
            if !filtered && !passes(filter, &self.row, &self.env)? {
                continue;
            }
            // A lookup's row its own filter keeps, gathered for its values' key.
            if self.states[q].lookups.gathering.is_some() {
                self.gather(q);
            }
            if !passes(joining, &self.row, &self.env)? {
                continue;
            }
            for &g in &self.ending[q] {
                self.matched[g] = true;
                if !keeps(self.fills[g].after.as_ref(), &self.row, &self.env)? {
                    continue 'rows;
                }
            }
            return Ok(true);
        }
    }

    /// Gathers the row of step `q` in the joined row for its lookup's key
    /// (`docs/sql-new-reads-plan.md`, section 6), its bytes counted against the budget; past
    /// it, the gathering dropped and its bytes given back.
    fn gather(&mut self, q: usize) {
        let row = self.held_row(q);
        let bytes = held_bytes(&row);
        let gathering = (self.states[q].lookups.gathering.as_mut()).expect("a gathering");
        if bytes > self.left {
            self.left += gathering.bytes;
            self.states[q].lookups.gathering = None;
            return;
        }
        self.left -= bytes;
        gathering.bytes += bytes;
        gathering.rows.push(row);
    }

    /// Step `q`'s cursor has given its last row: a lookup's rows gathered, read whole and
    /// with no error, kept by its values' key, among the kept where its plan says and there
    /// is room, else as its last key's where it says, else dropped, their bytes given back
    /// (`docs/sql-new-reads-plan.md`, section 6).
    fn lookup_ended(&mut self, q: usize) {
        let Some(gathering) = self.states[q].lookups.gathering.take() else {
            return;
        };
        let Reading::Lookup { looking, .. } = self.steps[q].read else {
            unreachable!("a lookup gathers");
        };
        let lookups = &mut self.states[q].lookups;
        let rows: std::rc::Rc<[Vec<Value>]> = gathering.rows.into();
        if looking.kept && lookups.kept.len() < KEPT_LOOKUPS {
            lookups.kept.insert(gathering.key, rows);
            return;
        }
        if looking.last {
            if let Some((_, _, bytes)) = lookups.last.take() {
                self.left += bytes;
            }
            lookups.last = Some((gathering.key, rows, gathering.bytes));
            return;
        }
        self.left += gathering.bytes;
    }

    /// The rows kept for step `q`'s lookup of `key`, among those kept or its last key's.
    fn kept_rows(&self, q: usize, key: &[u8]) -> Option<std::rc::Rc<[Vec<Value>]>> {
        let lookups = &self.states[q].lookups;
        if let Some(rows) = lookups.kept.get(key) {
            return Some(rows.clone());
        }
        match &lookups.last {
            Some((last, rows, _)) if last.as_slice() == key => Some(rows.clone()),
            _ => None,
        }
    }

    /// NULL in every column of every step of group `g`.
    fn nulls(&mut self, g: usize) {
        let fill = &self.fills[g];
        for q in fill.first..=fill.last {
            let start = self.steps[q].start;
            for slot in &mut self.row[start..start + self.states[q].width] {
                *slot = Value::Null;
            }
        }
    }

    /// Whether the row of group `g`'s NULLs passes the conjuncts that wait for it, and for
    /// each group around it that ends where it does, the inner first.
    fn after_nulls(&mut self, g: usize) -> Result<bool, Error> {
        let last = self.fills[g].last;
        let from = (self.ending[last].iter())
            .position(|&h| h == g)
            .expect("a group ends at its last step");
        for i in from..self.ending[last].len() {
            let h = self.ending[last][i];
            if h != g {
                self.matched[h] = true;
            }
            if !keeps(self.fills[h].after.as_ref(), &self.row, &self.env)? {
                return Ok(false);
            }
        }
        Ok(true)
    }
}
