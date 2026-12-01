//! Running a join (`docs/sql-joins-plan.md`, sections 7 to 9 and 11): the loops.
//!
//! - **The joined row is one buffer**, the sources' columns side by side in the order
//!   written; each step writes its row at its start, so that every filter reads it as
//!   any row.
//! - **The first step** is read once, as a one-table query's source; each row its filter
//!   keeps is an outer row for the second.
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

use super::{Factor, Span, bounds, by_id, get, keeps, made, no_row, note};
use crate::magoi::{self, Connector};
use crate::model::tables::{Table, Tx, Value};
use crate::sql::Error;
use crate::sql::expr::eval::Env;
use crate::sql::names;
use crate::sql::plan::index::{Made, ranges_for};
use crate::sql::plan::{Access, Fill, Ids, Range, Reading, Source, Step};

/// The bytes a held row is counted as taking: a fixed number for each value, and the
/// bytes of a TEXT or a BLOB.
pub(in crate::sql) fn held_bytes(row: &[Value]) -> u64 {
    let fixed = std::mem::size_of::<Value>() as u64;
    row.iter()
        .map(|v| {
            fixed
                + match v {
                    Value::Text(t) => t.len() as u64,
                    Value::Blob(b) => b.len() as u64,
                    _ => 0,
                }
        })
        .sum()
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
#[derive(Clone, Copy)]
pub(super) struct View<'a> {
    pub(super) source: &'a Source,
    pub(super) start: usize,
    pub(super) read: &'a Reading,
    pub(super) in_order: bool,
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
        }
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

type RowsIter<'a> = Box<dyn Iterator<Item = Result<(u64, Vec<Value>), magoi::Error>> + 'a>;

type IdsIter<'a> = Box<dyn Iterator<Item = Result<u64, magoi::Error>> + 'a>;

/// An open read of a table, giving its rows in row id order, or in its index's.
enum Stream<'a> {
    /// The rows of `ranges` of `index` in the index's order, or its reverse: each range's
    /// ids in turn as the index gives them, each row read by its id as it comes, no id
    /// gathered (`docs/sql-ordered-reads-plan.md`, section 4).
    InOrder(Box<InOrder<'a>>),
    Empty,
    /// A scan: every row.
    Scan(RowsIter<'a>),
    /// A system table's rows, made from the schemas.
    Made(std::vec::IntoIter<Vec<Value>>),
    /// The rows of sorted ids, each read by its id.
    ById {
        table: &'a Table,
        ids: std::vec::IntoIter<u64>,
    },
    /// The rows of sorted ids, by one walk of the table from the first of them on,
    /// nothing read after the last.
    Walk {
        table: &'a Table,
        rows: RowsIter<'a>,
        ids: std::vec::IntoIter<u64>,
    },
}

/// Where a read in an index's order is: its table, the index, the ranges and whether they
/// are read last to first, the next range's place, and the ids of the range in hand.
struct InOrder<'a> {
    table: &'a Table,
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
                    Some(id) => return Ok(Some(get(tx, self.table, id?)?)),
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
            let ids = match self.backward {
                true => tx.index_range_rev(self.table, self.index, from, to)?,
                false => tx.index_range(self.table, self.index, from, to)?,
            };
            self.ids = Some(Box::new(ids));
        }
    }
}

impl<'a> Stream<'a> {
    fn next<C: Connector>(&mut self, tx: &'a Tx<C>) -> Result<Option<Vec<Value>>, Error> {
        match self {
            Stream::Empty => Ok(None),
            Stream::InOrder(read) => read.next(tx),
            Stream::Scan(rows) => match rows.next() {
                None => Ok(None),
                Some(item) => {
                    let (_, values) = item?;
                    note::walked();
                    Ok(Some(values))
                }
            },
            Stream::Made(rows) => Ok(rows.next()),
            Stream::ById { table, ids } => match ids.next() {
                None => Ok(None),
                Some(id) => Ok(Some(get(tx, table, id)?)),
            },
            Stream::Walk { table, rows, ids } => {
                let Some(wanted) = ids.next() else {
                    return Ok(None);
                };
                loop {
                    let Some(item) = rows.next() else {
                        return Err(no_row(table));
                    };
                    let (id, values) = item?;
                    note::walked();
                    if id < wanted {
                        continue;
                    }
                    if id > wanted {
                        return Err(no_row(table));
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
    /// Its rows its filter keeps, in row id order.
    Rows(Vec<Vec<Value>>),
    /// Past the budget: read again for each outer row.
    Again,
}

/// Where a step is in the rows it tries for the outer row in hand.
enum Cursor<'a> {
    Empty,
    /// The next of the held rows.
    Held(usize),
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
}

/// A place in the loops: a step tried for the outer row in hand, or a group's row of
/// NULLs, given once.
#[derive(Clone, Copy)]
struct Frame {
    at: usize,
    fill: Option<usize>,
    done: bool,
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
        }
    }

    fn run(
        &mut self,
        each: &mut impl FnMut(Vec<Value>) -> Result<ControlFlow<()>, Error>,
    ) -> Result<(), Error> {
        let n = self.steps.len();
        let mut frames: Vec<Frame> = Vec::with_capacity(n);
        self.enter(0, &mut frames)?;
        while let Some(&frame) = frames.last() {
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
                            return Ok(());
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
                    return Ok(());
                }
            } else {
                self.enter(next, &mut frames)?;
            }
        }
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
        self.states[q].cursor = self.cursor(q)?;
        frames.push(Frame {
            at: q,
            fill: None,
            done: false,
        });
        Ok(())
    }

    /// The cursor of step `q` for the outer row in hand.
    fn cursor(&mut self, q: usize) -> Result<Cursor<'a>, Error> {
        let (read, source): (&'a Reading, &'a Source) = (self.steps[q].read, self.steps[q].source);
        match read {
            Reading::Held { access, filter, .. } => {
                if q == 0 {
                    return Ok(Cursor::Stream(self.open(q, access)?));
                }
                if let Held::Unread = self.states[q].held {
                    self.hold(q, access, filter.as_ref())?;
                }
                Ok(match self.states[q].held {
                    Held::Rows(_) => Cursor::Held(0),
                    _ => Cursor::Stream(self.open(q, access)?),
                })
            }
            Reading::Lookup {
                index, values, ids, ..
            } => {
                let Source::Table(table, _) = source else {
                    unreachable!("a system table has no index");
                };
                let ix = (table.indexes())
                    .find(|ix| ix.name() == index)
                    .expect("the plan's index is the table's");
                let tx = self.tx;
                let mut length = || Ok(tx.index_len(table, index)?);
                let env = self.env;
                match ranges_for(ix, table.columns(), values, &self.row, &env, &mut length)? {
                    Made::Nothing => Ok(Cursor::Empty),
                    Made::Scan => {
                        debug_assert!(!self.steps[q].in_order, "a chain's lookup made a scan");
                        Ok(Cursor::Stream(Stream::Scan(Box::new(tx.rows(table, 0)?))))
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
                table,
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
        let (start, width) = (self.steps[q].start, self.states[q].width);
        let mut stream = self.open(q, access)?;
        let mut rows = Vec::new();
        let mut bytes = 0u64;
        while let Some(values) = stream.next(self.tx)? {
            self.place(q, values);
            if keeps(filter, &self.row, &self.env)? {
                let row = self.row[start..start + width].to_vec();
                bytes += held_bytes(&row);
                if bytes > self.left {
                    self.states[q].held = Held::Again;
                    return Ok(());
                }
                rows.push(row);
            }
        }
        self.left -= bytes;
        self.states[q].held = Held::Rows(rows);
        Ok(())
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
            (Source::Table(table, _), Access::Scan) => {
                Ok(Stream::Scan(Box::new(tx.rows(table, 0)?)))
            }
            (Source::System(system, _), Access::Scan) => {
                let schemas = names::schemas(tx, *system)?;
                Ok(Stream::Made(system.rows(&schemas).into_iter()))
            }
            // Its rows, made at most once a statement, read again from those kept.
            (Source::Derived(derived), Access::Scan) => {
                let rows = self.env.subqueries.derived(derived)?;
                Ok(Stream::Made(Vec::clone(&rows).into_iter()))
            }
            (Source::Table(table, _), Access::Index { index, ranges, .. }) => {
                self.ids(q, table, index, ranges)
            }
            // Made when the read opens: of the joined row as it stands, and of the run.
            (Source::Table(table, _), Access::Made { index, values, .. }) => {
                let env = self.env;
                match made(tx, table, index, values, &self.row, &env)? {
                    Made::Nothing => Ok(Stream::Empty),
                    Made::Scan => Ok(Stream::Scan(Box::new(tx.rows(table, 0)?))),
                    Made::Ranges(ranges) => self.ids(q, table, index, &ranges),
                }
            }
            (
                Source::System(..) | Source::Derived(_),
                Access::Index { .. } | Access::Made { .. },
            ) => {
                unreachable!("a system table and a subquery in FROM have no index")
            }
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
                table,
                index,
                ranges: std::borrow::Cow::Borrowed(ranges),
                backward: *ids == Ids::InReverseOrder,
                at: 0,
                ids: None,
            })));
        }
        if is_whole(ranges) {
            return Ok(Stream::Scan(Box::new(self.tx.rows(table, 0)?)));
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
                Ok(Stream::Scan(Box::new(self.tx.rows(table, 0)?)))
            }
            Made::Ranges(ranges) if self.steps[q].in_order => {
                Ok(Stream::InOrder(Box::new(InOrder {
                    table,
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
        if by_id {
            Ok(Stream::ById {
                table,
                ids: ids.into_iter(),
            })
        } else {
            let rows = Box::new(tx.rows(table, ids[0])?);
            Ok(Stream::Walk {
                table,
                rows,
                ids: ids.into_iter(),
            })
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
            if q == 0 {
                if self.read >= self.first {
                    self.gave_up = true;
                    return Ok(false);
                }
                self.read += 1;
            }
            let state = &mut self.states[q];
            let (values, filtered) = match &mut state.cursor {
                Cursor::Empty => return Ok(false),
                Cursor::Held(next) => {
                    let Held::Rows(rows) = &state.held else {
                        unreachable!("a held cursor over held rows");
                    };
                    let Some(row) = rows.get(*next) else {
                        return Ok(false);
                    };
                    *next += 1;
                    (row.clone(), true)
                }
                Cursor::Stream(stream) => match stream.next(self.tx)? {
                    Some(values) => (values, false),
                    None => return Ok(false),
                },
            };
            self.place(q, values);
            if !filtered && !keeps(filter, &self.row, &self.env)? {
                continue;
            }
            if !keeps(joining, &self.row, &self.env)? {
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
