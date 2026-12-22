//! Random compounds against an oracle written apart (`docs/sql-union-plan.md`, sections
//! 3, 10 and 11, `union_oracle`), on `oracle`'s twins: `ix` with indexes and `sc` with
//! none, of `model`'s columns and rows.
//!
//! A compound is two to five arms of one to three result columns, each column standing
//! for a column of [`COLUMNS`] of its type and collation, by whose name the first arm
//! aliases it; an arm's item is that column, an untyped NULL now and then, or one of
//! `model`'s expressions of its type (a TEXT one under a `COLLATE` of the column's
//! collation); an arm's `WHERE` is `oracle`'s, which an index answers or not. The
//! operators are mixed; the tail is up to two keys, result columns or `model`'s
//! expressions over them, and a window now and then.
//!
//! 1. **The reference** (every table scanned, on `sc`) against section 10's oracle: each
//!    arm's rows by `model`'s reference evaluator, as a statement of its own, then
//!    appended, a plain `UNION`'s once arms' rows dropped where equal to one before, by a
//!    comparison written here, sorted by the keys by `model`'s evaluator and cut to the
//!    window. Where an arm fails, the reference fails with its error, or with a sort
//!    key's, or with a window gives rows, the window filled first (with no key, or keys
//!    that fold to constants and order nothing). It takes a filter's conjuncts in the order
//!    written, as the oracle does (`docs/sql-filter-order-plan.md`, section 9); every other
//!    plan in the default order, those that cannot fail first, held to it wherever it runs,
//!    which holds that plan's section 3.
//! 2. **Each plan** chosen on `ix`, at the factors 0, `WALK_FACTOR` and `u64::MAX` and at
//!    the factor of the table's length, and planned with no section of
//!    `docs/sql-heuristics-plan.md` on (`Tuning::NONE`) at the three factors (its section
//!    13), gives the reference's rows in its order wherever the reference runs.
//! 3. **The same compound as a subquery** in `FROM` gives its rows in its order, and
//!    after `IN` (of a row for two columns or more) keeps the rows of `sc` equal to one.
//! 4. **Every other compound that ran, planned under `Counts::Always`**
//!    (`docs/sql-counts-plan.md`, section 12), each arm's read by cost, every range
//!    counted, and as each of its first four candidates, gives the reference's rows in
//!    its order: an arm on one table is read in row id order by any index.
//!
//! Where check 2's plan carries the compound's tail into its arms
//! (`docs/sql-ordered-reads-plan.md`, section 11), its rows and those of check 4 are held
//! by `order_oracle`'s rule of ties: the window's rows have the reference's keys place by
//! place, and a row that ties with none outside the window is among them; and the compound
//! planned with that section off (`InOrder::arms`) gives the reference's rows exactly.
//!
//! Every run that hands the rows of a subquery in `FROM` on gives the rows it gives with every
//! one held, in the same order (`docs/sql-from-rows-plan.md`, section 6,
//! `support::run_both`, counted).

use std::cmp::Ordering;

use super::model::{self, COLUMNS, E, Failure, Gen, K, e, key_collation, write};
use super::oracle::{indexes, random_where, twins};
use super::support::{
    ANALYSED_SEED, Facts, SUBJOINED_SEED, analysed, check_known, subjoined_share,
};
use super::support::{Sim, both, run_both, setup_tables};
use crate::model::tables::{Index, Tx, Value};
use crate::sql::exec::note::{self, Rule};
use crate::sql::exec::{self, Factor};
use crate::sql::plan::{Choices, Counts, InOrder, LoopOrder, Node, Pick, Reads, Tuning};
use crate::sql::{self, Error, Params};
use crate::test_support::{Rng, reference_cmp};

/// A compound: the column of [`COLUMNS`] each result column stands for, its arms, the
/// operator before each arm but the first (`true` for `UNION ALL`), its sort keys
/// (each over the result row, and whether it is `DESC`) and its window.
struct Compound {
    columns: Vec<usize>,
    arms: Vec<Arm>,
    all: Vec<bool>,
    keys: Vec<(E, bool)>,
    window: Option<(u64, u64)>,
}

/// An arm: its items, one a result column, and its `WHERE`.
struct Arm {
    items: Vec<E>,
    filter: E,
}

impl Compound {
    /// How many of the first arms' rows are given once (section 3).
    fn once(&self) -> usize {
        match self.all.iter().rposition(|all| !all) {
            Some(i) => i + 2,
            None => 0,
        }
    }
}

/// Whether column `c` of [`COLUMNS`] is TEXT under `nocase`.
fn nocase(c: usize) -> bool {
    COLUMNS[c].2 == Some("nocase")
}

/// An item of the result column that stands for `c`: the column itself, an untyped
/// NULL one time in eight, or `model`'s expression of its type or of none, a TEXT one
/// under the column's collation written.
fn item(g: &mut Gen, c: usize) -> E {
    let (_, ty, collation) = COLUMNS[c];
    if g.rng.one_in(8) {
        return e(K::Lit(Value::Null));
    }
    if g.rng.one_in(2) {
        return e(K::Col(c));
    }
    // The generator's expression of a type can be of another where a NULL is an operand
    // (`NULL - 1` is an INTEGER): then the column.
    let expr = g.of(ty, 2);
    if model::type_of(&expr).is_some_and(|t| t != ty) {
        return e(K::Col(c));
    }
    match collation {
        Some(name) => e(K::Collate(Box::new(expr), name)),
        None => expr,
    }
}

/// A sort key: a result column, or `model`'s expression over the result columns, its
/// columns each made the result column of its type and collation; `None` where one has
/// none.
fn key(g: &mut Gen, columns: &[usize]) -> Option<E> {
    if g.rng.one_in(2) {
        let j = g.rng.below(columns.len() as u64) as usize;
        let mut k = e(K::Col(columns[j]));
        k.qualify(&mut |c| (COLUMNS[c].0.to_string(), j));
        return Some(k);
    }
    let ty = COLUMNS[g.pick(columns)].1;
    let mut k = g.of(ty, 1);
    let mut fits = true;
    k.qualify(&mut |c| {
        let at = columns
            .iter()
            .position(|&r| COLUMNS[r].1 == COLUMNS[c].1 && COLUMNS[r].2 == COLUMNS[c].2);
        match at {
            Some(j) => (COLUMNS[columns[j]].0.to_string(), j),
            None => {
                fits = false;
                (String::new(), 0)
            }
        }
    });
    // A bare integer is a column's position, which is refused.
    (fits && !k.is_integer_literal()).then_some(k)
}

/// A random compound over `indexes`' columns.
fn compound(g: &mut Gen, indexes: &[Index]) -> Compound {
    let width = 1 + g.rng.below(3) as usize;
    let mut columns: Vec<usize> = Vec::with_capacity(width);
    while columns.len() < width {
        let c = g.rng.below(COLUMNS.len() as u64) as usize;
        if !columns.contains(&c) {
            columns.push(c);
        }
    }
    let n = 2 + g.rng.below(4) as usize;
    let mut arms: Vec<Arm> = Vec::with_capacity(n);
    for _ in 0..n {
        let items = columns.iter().map(|&c| item(g, c)).collect();
        let filter = random_where(g, indexes);
        arms.push(Arm { items, filter });
    }
    // Every result column is of a type: in an arm drawn for each, the column itself
    // (`model`'s expressions of a type can be an untyped NULL).
    for (j, &c) in columns.iter().enumerate() {
        let a = g.rng.below(n as u64) as usize;
        arms[a].items[j] = e(K::Col(c));
    }
    let all = (1..n).map(|_| g.rng.one_in(2)).collect();
    let keys = match g.rng.below(3) {
        0 => Vec::new(),
        k => (0..k)
            .filter_map(|_| key(g, &columns).map(|k| (k, g.rng.one_in(3))))
            .collect(),
    };
    let window = g.rng.one_in(2).then(|| {
        let count = if g.rng.one_in(8) {
            0
        } else {
            1 + g.rng.below(6)
        };
        let offset = if g.rng.one_in(3) { g.rng.below(5) } else { 0 };
        (count, offset)
    });
    Compound {
        columns,
        arms,
        all,
        keys,
        window,
    }
}

/// The compound's text on `table`, its expressions' spans set where they are written,
/// after `prefix`; and where its `ORDER BY` begins.
fn text_of(c: &mut Compound, table: &str, prefix: &str) -> (String, usize) {
    let mut out = String::from(prefix);
    let Compound {
        columns,
        arms,
        all,
        keys,
        window,
    } = c;
    for (a, arm) in arms.iter_mut().enumerate() {
        if a > 0 {
            out.push_str(if all[a - 1] { " UNION ALL " } else { " UNION " });
        }
        out.push_str("SELECT ");
        for (j, item) in arm.items.iter_mut().enumerate() {
            if j > 0 {
                out.push_str(", ");
            }
            write(item, &mut out);
            if a == 0 {
                out.push_str(&format!(" AS {}", COLUMNS[columns[j]].0));
            }
        }
        out.push_str(&format!(" FROM {table} WHERE "));
        write(&mut arm.filter, &mut out);
    }
    let order = out.len();
    for (i, (k, descending)) in keys.iter_mut().enumerate() {
        out.push_str(if i == 0 { " ORDER BY " } else { ", " });
        write(k, &mut out);
        if *descending {
            out.push_str(" DESC");
        }
    }
    if let Some((count, offset)) = window {
        out.push_str(&format!(" LIMIT {count}"));
        if *offset > 0 {
            out.push_str(&format!(" OFFSET {offset}"));
        }
    }
    (out, order)
}

/// Whether two result rows are equal, as a plain `UNION` compares them.
fn equal(columns: &[usize], a: &[Value], b: &[Value]) -> bool {
    (columns.iter().enumerate())
        .all(|(j, &c)| reference_cmp(nocase(c), &a[j], &b[j]) == Ordering::Equal)
}

/// What section 10's oracle says the compound gives: `Expected::Rows`, the error of
/// `Expected::Fails`, or, where an arm fails, its error, a sort key's or rows.
#[derive(Debug)]
enum Expected {
    Rows(Vec<Vec<Value>>),
    Fails(Failure),
    /// An arm failed with this error, and these are the rows the arms before it gave:
    /// the compound fails with it, or with a sort key's where it has keys, or, where it
    /// has a window and no key that reads a column (keys of constants fold and order
    /// nothing), gives the window's rows, filled before the failing row was reached.
    ArmFails(Failure, Vec<Vec<Value>>),
}

/// The oracle: each arm by `model`'s reference over `rows`, then section 3's rows made
/// of them, then the tail.
fn oracle(c: &Compound, rows: &[Vec<Value>]) -> Expected {
    if c.window.is_some_and(|(count, _)| count == 0) {
        return Expected::Rows(Vec::new());
    }
    let once = c.once();
    let mut given: Vec<Vec<Value>> = Vec::new();
    for (a, arm) in c.arms.iter().enumerate() {
        let arm_rows = match model::reference(rows, &arm.filter, &arm.items) {
            Ok(r) => r,
            Err(f) => return Expected::ArmFails(f, given),
        };
        for mut row in arm_rows {
            row.remove(0);
            if a < once && given.iter().any(|g| equal(&c.columns, g, &row)) {
                continue;
            }
            given.push(row);
        }
    }
    // The keys of each row in the order given, and the first that fails.
    let mut keyed = Vec::with_capacity(given.len());
    for row in given {
        let mut values = Vec::with_capacity(c.keys.len());
        for (k, _) in &c.keys {
            match model::eval(k, &row) {
                Ok(v) => values.push(v),
                Err(f) => return Expected::Fails(f),
            }
        }
        keyed.push((values, row));
    }
    // A stable sort, so that ties come as given.
    keyed.sort_by(|(x, _), (y, _)| {
        for ((k, descending), (a, b)) in c.keys.iter().zip(x.iter().zip(y)) {
            let o = reference_cmp(key_collation(k) == "nocase", a, b);
            let o = if *descending { o.reverse() } else { o };
            if o != Ordering::Equal {
                return o;
            }
        }
        Ordering::Equal
    });
    let mut out: Vec<Vec<Value>> = keyed.into_iter().map(|(_, row)| row).collect();
    if let Some((count, offset)) = c.window {
        out = out
            .into_iter()
            .skip(offset as usize)
            .take(count as usize)
            .collect();
    }
    Expected::Rows(out)
}

/// The layer's rows of `text` in `tx` under `choices`, at `factor`, or its evaluation
/// error. Any other error fails the test.
fn layer(
    tx: &mut Tx<Sim>,
    text: &str,
    choices: &Choices,
    factor: impl Into<Factor>,
) -> model::Rows {
    let prepared = sql::prepare(text).unwrap_or_else(|err| panic!("{text}: {err}"));
    let plan = sql::create_plan_with(tx, &prepared, &Params::new(), choices)
        .unwrap_or_else(|err| panic!("{text}: {err:?}"));
    super::support::check_text(&plan);
    match run_both(tx, plan, factor, u64::MAX) {
        Ok(result) => Ok(result.rows().to_vec()),
        Err(Error::Evaluation { what, span }) => Err((what, (span.start, span.end))),
        Err(err) => panic!("{text}: {err:?}"),
    }
}

/// What the checks met.
#[derive(Debug, Default)]
struct Seen {
    ran: usize,
    exact_errors: usize,
    arm_failed: usize,
    plain: usize,
    keyed: usize,
    windowed: usize,
    rows: usize,
    by_index: usize,
    in_kept: usize,
    /// Compounds in `FROM` a condition around them was carried into.
    carried: usize,
    /// Check 4's plans by cost that counted a range, and the compounds whose plans as
    /// their first and their second candidates differed.
    counted: usize,
    two_candidates: usize,
    /// Compounds planned again after `ANALYZE` (`docs/sql-statistics-plan.md`, section
    /// 12), and those whose plan read a table's rows from its statistics.
    analysed_ran: usize,
    analysed_met: usize,
    /// Check 2's runs planned with no section of `docs/sql-heuristics-plan.md` on, and those
    /// run at the factor of the table's length (its section 13).
    untuned: usize,
    measured: usize,
    /// Compounds whose arms were given the compound's tail
    /// (`docs/sql-ordered-reads-plan.md`, section 11), and the rows of their windows that
    /// tie with one outside.
    tails: usize,
    ties: usize,
}

/// Whether `node`, a compound's, gives an arm the compound's tail
/// (`docs/sql-ordered-reads-plan.md`, section 11): an arm with a window, which no arm has
/// of its own.
fn has_tails(node: &Node) -> bool {
    let Node::Union(union) = node else {
        return false;
    };
    (union.arms.iter()).any(|arm| match arm {
        Node::Query { window, .. } | Node::Join { window, .. } => window.is_some(),
        _ => false,
    })
}

/// `got` against `want`, the reference's rows of `c` in its window, by `order_oracle`'s
/// rule of ties, `whole` the reference's every row: as many rows; the keys of each, place by
/// place, the reference's; and every row of `want` that ties with no row of `whole` outside
/// the window among `got`. The rows that tie with one outside, counted.
fn by_ties(c: &Compound, got: &[Vec<Value>], want: &[Vec<Value>], whole: &[Vec<Value>]) -> usize {
    let (count, offset) = c.window.expect("a window");
    let keys = |row: &[Value]| -> Vec<Value> {
        (c.keys.iter())
            .map(|(k, _)| model::eval(k, row).expect("the reference ran"))
            .collect()
    };
    let compare = |a: &[Value], b: &[Value]| {
        let (x, y) = (keys(a), keys(b));
        for ((k, descending), (a, b)) in c.keys.iter().zip(x.iter().zip(&y)) {
            let o = reference_cmp(key_collation(k) == "nocase", a, b);
            let o = if *descending { o.reverse() } else { o };
            if o != Ordering::Equal {
                return o;
            }
        }
        Ordering::Equal
    };
    assert_eq!(got.len(), want.len(), "{got:?}\n{want:?}");
    for (place, (a, b)) in got.iter().zip(want).enumerate() {
        assert!(compare(a, b).is_eq(), "{a:?} at {place}, not {b:?}");
    }
    let (offset, count) = (offset as usize, count as usize);
    let mut ties = 0;
    for row in want {
        let outside = (whole.iter().enumerate())
            .filter(|(i, _)| *i < offset || *i >= offset + count)
            .any(|(_, o)| compare(o, row).is_eq());
        if outside {
            ties += 1;
        } else {
            assert!(got.contains(row), "{row:?} left out\n{got:?}");
        }
    }
    ties
}

#[test]
fn random_compounds_against_an_oracle() {
    let mut facts = Facts::default();
    let (_c, _magoi, db) = setup_tables("sql_union_oracle");
    let seed = std::env::var("UNION_ORACLE_SEED")
        .ok()
        .and_then(|n| n.parse().ok());
    let mut rng = Rng::new(seed.unwrap_or(1_126));
    let rows = model::rows(&mut rng, 30);
    let mut tx = db.begin().unwrap();
    twins(&mut tx, &rows);
    tx.commit().unwrap();
    let indexes = indexes();
    let count: usize = std::env::var("UNION_ORACLE_N")
        .ok()
        .and_then(|n| n.parse().ok())
        .unwrap_or(300);
    // As written, as the oracle takes a filter's conjuncts (`docs/sql-filter-order-plan.md`,
    // section 9).
    let held = super::support::written(&Choices {
        order: LoopOrder::Chosen,
        reads: Reads::Held,
        lengths: None,
        ..Default::default()
    });
    let chosen = Choices::default();
    let untuned = Choices {
        tuning: Some(Tuning::NONE),
        ..Choices::default()
    };
    let no_tails = Choices {
        in_order: Some(InOrder {
            arms: false,
            ..InOrder::ALL
        }),
        ..Choices::default()
    };
    let mut seen = Seen::default();
    let mut with_statistics = analysed(&db);
    let mut share = Rng::new(ANALYSED_SEED);
    // A share planned with its first arm's subquery made a join, drawn apart
    // (`docs/sql-subquery-joins-plan.md`, section 18), and those a rule fired on.
    let mut joined_share = Rng::new(SUBJOINED_SEED);
    let (mut subjoined_ran, mut subjoined_met) = (0, 0);
    for _ in 0..count {
        let mut g = Gen { rng: &mut rng };
        let mut c = compound(&mut g, &indexes);
        let (scanned, order) = text_of(&mut c, "sc", "");
        let mut tx = db.begin().unwrap();
        // Check 1: the reference against the oracle.
        let reference = layer(&mut tx, &scanned, &held, 16);
        match (oracle(&c, &rows), &reference) {
            (Expected::Rows(want), got) => assert_eq!(got, &Ok(want), "{scanned}"),
            (Expected::Fails(want), got) => {
                assert_eq!(got, &Err(want), "{scanned}");
                seen.exact_errors += 1;
            }
            (Expected::ArmFails(f, before), got) => {
                seen.arm_failed += 1;
                let fits = match got {
                    Err(e) if *e == f => true,
                    // A sort key's error, at a key.
                    Err((_, span)) => !c.keys.is_empty() && span.0 >= order,
                    // A window filled before the failing row is reached: with no key, or
                    // keys that read no column and fold to constants, which the plan
                    // leaves out. Its rows begin with the window of the rows before the
                    // failing arm, and fill it.
                    Ok(rows) => match c.window {
                        Some((count, offset))
                            if c.keys.iter().all(|(k, _)| k.fields().is_empty()) =>
                        {
                            let first: Vec<Vec<Value>> = (before.iter())
                                .skip(offset as usize)
                                .take(count as usize)
                                .cloned()
                                .collect();
                            rows.len() as u64 == count && rows.starts_with(&first)
                        }
                        _ => false,
                    },
                };
                assert!(fits, "{scanned}: the arm's {f:?}, got {got:?}");
            }
        }
        let Ok(want) = reference else {
            continue;
        };
        seen.ran += 1;
        check_known(&tx, &scanned, &want, true, &mut facts);
        seen.rows += want.len();
        seen.plain += usize::from(c.once() > 0);
        seen.keyed += usize::from(!c.keys.is_empty());
        seen.windowed += usize::from(c.window.is_some());
        // Check 2: each plan on the indexed twin, rows and order.
        let (indexed, _) = text_of(&mut c, "ix", "");
        let plan = sql::create_plan(&tx, &sql::prepare(&indexed).unwrap(), &Params::new()).unwrap();
        super::support::check_text(&plan);
        // Where the arms are given the compound's tail, the reference's every row, for the
        // rule of ties.
        let tails = has_tails(&plan.0);
        let whole = match tails {
            true => {
                let window = c.window.take();
                let whole = oracle(&c, &rows);
                c.window = window;
                match whole {
                    Expected::Rows(whole) => Some(whole),
                    _ => None,
                }
            }
            false => None,
        };
        seen.tails += usize::from(whole.is_some());
        let mut held = |got: model::Rows, what: &str| match &whole {
            Some(whole) => {
                let got = got.unwrap_or_else(|e| panic!("{what}: {e:?}"));
                seen.ties += by_ties(&c, &got, &want, whole);
            }
            None => assert_eq!(got, Ok(want.clone()), "{what}"),
        };
        let plan = format!("{plan:?}");
        seen.by_index += usize::from(plan.contains("Index {") || plan.contains("Made {"));
        // As chosen at three factors and at the factor of the table's length, and with no
        // section of `docs/sql-heuristics-plan.md` on at three factors (its section 13).
        for (choices, factor) in [
            (&chosen, Factor::Fixed(0)),
            (&chosen, Factor::Fixed(exec::WALK_FACTOR)),
            (&chosen, Factor::Fixed(u64::MAX)),
            (&chosen, Factor::Measured),
            (&untuned, Factor::Fixed(0)),
            (&untuned, Factor::Fixed(exec::WALK_FACTOR)),
            (&untuned, Factor::Fixed(u64::MAX)),
        ] {
            let got = layer(&mut tx, &indexed, choices, factor);
            let tuning = choices.tuning;
            held(got, &format!("{indexed} at {factor:?}, {tuning:?}"));
            seen.untuned += usize::from(tuning.is_some());
            seen.measured += usize::from(factor == Factor::Measured);
        }
        // With the arms given no tail: the reference's rows exactly.
        let got = layer(&mut tx, &indexed, &no_tails, Factor::Fixed(0));
        assert_eq!(got, Ok(want.clone()), "{indexed}, no tails");
        // Check 4: every other compound that ran, under `Counts::Always`.
        if seen.ran % 2 == 0 {
            let prepared = sql::prepare(&indexed).unwrap();
            let mut plans = Vec::new();
            for pick in [
                Pick::Chosen,
                Pick::Nth(0),
                Pick::Nth(1),
                Pick::Nth(2),
                Pick::Nth(3),
            ] {
                let picked = Choices {
                    counts: Some(Counts::Always),
                    pick: Some(pick),
                    ..Choices::default()
                };
                note::counts();
                let plan = sql::create_plan_with(&tx, &prepared, &Params::new(), &picked).unwrap();
                seen.counted += usize::from(pick == Pick::Chosen && note::counts() > 0);
                plans.push(format!("{:?}", plan.0));
                let got = layer(&mut tx, &indexed, &picked, exec::WALK_FACTOR);
                held(got, &format!("{indexed}, {pick:?}"));
            }
            seen.two_candidates += usize::from(plans[1] != plans[2]);
        }
        // A share planned again after `ANALYZE`, as chosen: the reference's rows in its
        // order.
        if share.one_in(2) {
            note::analysed_reads();
            let got = layer(&mut with_statistics, &indexed, &chosen, exec::WALK_FACTOR);
            seen.analysed_met += usize::from(note::analysed_reads() > 0);
            assert_eq!(got, Ok(want.clone()), "{indexed}, analysed");
            seen.analysed_ran += 1;
        }
        // A share with a correlated `EXISTS` on `i` in its first arm, made a join: the
        // reference's sequence on the same text, each arm read in row id order.
        if joined_share.one_in(2) {
            let exists = "EXISTS (SELECT 1 FROM ix x WHERE x.i = ix.i)";
            subjoined_met += usize::from(subjoined_share(&mut tx, &indexed, exists, true, None));
            subjoined_ran += 1;
        }
        // Check 3: as a subquery in `FROM`, and after `IN`.
        let prefix = "SELECT * FROM (";
        let (inner, _) = text_of(&mut c, "sc", prefix);
        let from = format!("{inner}) s");
        assert_eq!(
            layer(&mut tx, &from, &chosen, 16),
            Ok(want.clone()),
            "{from}"
        );
        // A condition around it, carried into each arm (`docs/sql-from-merge-plan.md`,
        // section 9): the rows it keeps, in their order.
        let name = COLUMNS[c.columns[0]].0;
        let around = format!("{inner}) s WHERE s.{name} IS NOT NULL");
        let kept_rows: Vec<Vec<Value>> = (want.iter())
            .filter(|row| !row[0].is_null())
            .cloned()
            .collect();
        note::rules();
        let got = layer(&mut tx, &around, &chosen, 16);
        seen.carried += usize::from(note::rules()[Rule::Carried as usize] > 0);
        assert_eq!(got, Ok(kept_rows), "{around}");
        let operand: Vec<&str> = c.columns.iter().map(|&k| COLUMNS[k].0).collect();
        let operand = match operand.as_slice() {
            [one] => one.to_string(),
            many => format!("({})", many.join(", ")),
        };
        let prefix = format!("SELECT id FROM sc WHERE {operand} IN (");
        let (inner, _) = text_of(&mut c, "sc", &prefix);
        let within = format!("{inner}) ORDER BY id");
        let kept: Vec<Vec<Value>> = rows
            .iter()
            .filter(|row| {
                want.iter().any(|w| {
                    (c.columns.iter().enumerate()).all(|(j, &k)| {
                        !row[k].is_null()
                            && !w[j].is_null()
                            && reference_cmp(nocase(k), &row[k], &w[j]) == Ordering::Equal
                    })
                })
            })
            .map(|row| vec![row[0].clone()])
            .collect();
        seen.in_kept += kept.len();
        assert_eq!(layer(&mut tx, &within, &chosen, 16), Ok(kept), "{within}");
    }
    let both = both();
    eprintln!("union_oracle, handed on: {both:?}");
    assert!(both.handed_on > 0, "{both:?}");
    eprintln!("union_oracle: {seen:?}");
    eprintln!("union_oracle: {subjoined_ran} planned with joins, {subjoined_met} made one");
    assert!(
        subjoined_met > 50,
        "{subjoined_ran} planned with joins, {subjoined_met} made one"
    );
    assert!(seen.ran > count / 2 && seen.rows > count, "{seen:?}");
    assert!(
        seen.plain > count / 4 && seen.keyed > count / 4 && seen.windowed > count / 4,
        "{seen:?}"
    );
    assert!(
        seen.exact_errors > 0 && seen.arm_failed > count / 20,
        "{seen:?}"
    );
    assert!(
        seen.by_index > count / 4 && seen.in_kept > count / 4 && seen.carried > count / 10,
        "{seen:?}"
    );
    assert!(seen.counted > 40 && seen.two_candidates > 40, "{seen:?}");
    assert!(seen.analysed_ran > 50 && seen.analysed_met > 20, "{seen:?}");
    assert!(seen.untuned > 0 && seen.measured > 0, "{seen:?}");
    assert!(seen.tails > count / 20, "{seen:?}");
    facts.require("union_oracle", &["unique"]);
}
