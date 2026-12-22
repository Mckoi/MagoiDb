//! Shared helpers: running a statement, making tables through the Rust API, the spans
//! of a statement's parts, and the errors inside a result.

use crate::model::tables::{self, Column, Db, Index, TableDef, Tx, Type, Value};
use crate::sql::exec;
use crate::sql::plan::Node;
use crate::sql::{self, Error, NameError, Params, ResultSet, Span};
use crate::test_support::SimConnector;

pub(super) use crate::test_support::setup_tables;

pub(super) type Sim = SimConnector;

/// Prepares `text` and runs it in `tx` with no parameters.
pub(super) fn run(tx: &mut Tx<Sim>, text: &str) -> Result<ResultSet, Error> {
    let prepared = sql::prepare(text)?;
    sql::execute(tx, &prepared, &Params::new())
}

/// Runs the query `text` in `tx` with `params`, and gives its rows.
#[track_caller]
pub(super) fn query_with(tx: &mut Tx<Sim>, text: &str, params: &Params) -> Vec<Vec<Value>> {
    let prepared = sql::prepare(text).unwrap();
    match sql::execute(tx, &prepared, params) {
        Ok(result) => result.rows().to_vec(),
        Err(err) => panic!("{text}: {err:?}"),
    }
}

/// Runs the query `text` in `tx` with no parameters, and gives its rows.
#[track_caller]
pub(super) fn query(tx: &mut Tx<Sim>, text: &str) -> Vec<Vec<Value>> {
    query_with(tx, text, &Params::new())
}

/// Runs `text` in a transaction of its own, and commits it.
pub(super) fn run_committed(db: &Db<Sim>, text: &str) -> Result<ResultSet, Error> {
    let mut tx = db.begin()?;
    let result = run(&mut tx, text)?;
    tx.commit()?;
    Ok(result)
}

/// The span of the last `needle` in `text`.
pub(super) fn at(text: &str, needle: &str) -> Span {
    let start = text.rfind(needle).expect("the needle is in the text");
    Span::new(start, start + needle.len())
}

/// The span of the first `needle` in `text`.
pub(super) fn first(text: &str, needle: &str) -> Span {
    let start = text.find(needle).expect("the needle is in the text");
    Span::new(start, start + needle.len())
}

/// Asserts that `result` is a [`Error::Name`] of `kind`, for `name` as written at
/// `span`.
#[track_caller]
pub(super) fn assert_name<T: std::fmt::Debug>(
    result: Result<T, Error>,
    kind: NameError,
    name: &str,
    span: Span,
) {
    match result.unwrap_err() {
        Error::Name {
            kind: k,
            name: n,
            span: s,
        } => assert_eq!((k, n.as_str(), s), (kind, name, span)),
        err => panic!("not a name error: {err:?}"),
    }
}

/// The text of `plan` (`docs/sql-explain-plan.md`, section 11), checked as each oracle
/// checks every plan it makes: it is not empty, no line holds a line break, and the
/// indexes its `index` lines name are the indexes its `Debug` form names.
#[track_caller]
pub(super) fn check_text(plan: &crate::sql::Plan) -> String {
    // Nothing is left bound (`docs/sql-planner-form-plan.md`, section 6).
    assert!(crate::sql::plan::block::is_finished(&plan.0), "{plan:?}");
    let lines = crate::sql::explain::lines(&plan.0, false);
    assert!(!lines.is_empty(), "{plan:?}");
    for line in &lines {
        assert!(!line.contains(['\n', '\r']), "{line:?}");
        assert!(!line.trim().is_empty(), "an empty line: {plan:?}");
    }
    let mut written = std::collections::BTreeSet::new();
    for line in &lines {
        let line = line.trim_start();
        let name = if let Some(rest) = line.strip_prefix("index ") {
            &rest[..rest.find([':', ',']).expect("an index line has a colon")]
        } else if let Some(rest) = line.strip_prefix("drop index ") {
            &rest[..rest.find(" on ").expect("a drop index line has its table")]
        } else if let Some(at) = line.find(", by hops of index ") {
            // A grouping by hops (`docs/sql-new-reads-plan.md`, section 10).
            &line[at + ", by hops of index ".len()..]
        } else if let Some(at) = line.find(" from: ")
            && let Some(of) = line[at..].find("index ")
        {
            // An aggregate answered from an index (`docs/sql-new-reads-plan.md`, section 9).
            let rest = &line[at + of + "index ".len()..];
            &rest[..rest.find(':').unwrap_or(rest.len())]
        } else {
            continue;
        };
        let name = match name.strip_prefix('"').and_then(|n| n.strip_suffix('"')) {
            Some(quoted) => quoted.replace("\"\"", "\""),
            None => name.to_string(),
        };
        written.insert(name);
    }
    let debug = format!("{plan:?}");
    let mut named = std::collections::BTreeSet::new();
    let mut rest = debug.as_str();
    while let Some(i) = rest.find("index: \"") {
        let start = i + "index: \"".len();
        let end = start + rest[start..].find('"').expect("a name ends");
        named.insert(rest[start..end].to_string());
        rest = &rest[end..];
    }
    assert_eq!(written, named, "{}\n{debug}", lines.join("\n"));
    // The text with its numbers (`docs/sql-estimate-plan.md`, section 11): the same lines
    // and an `estimate:` line of whole numbers where a block was estimated, none empty
    // and none holding a line break.
    let estimated = crate::sql::explain::lines(&plan.0, true);
    let others: Vec<&String> = (estimated.iter())
        .filter(|l| !l.trim_start().starts_with("estimate: "))
        .collect();
    assert_eq!(others, lines.iter().collect::<Vec<_>>(), "{plan:?}");
    for line in &estimated {
        assert!(
            !line.contains(['\n', '\r']) && !line.trim().is_empty(),
            "{line:?}"
        );
        if let Some(numbers) = line.trim_start().strip_prefix("estimate: ") {
            assert!(!numbers.contains(['-', '.']), "{line:?}");
        }
    }
    lines.join("\n")
}

/// What `f` gives with no more than `most` subqueries in `FROM` handing their rows on at a time
/// on this thread (`docs/sql-from-rows-plan.md`, section 4), in place of
/// [`subquery::OPEN`](crate::sql::exec::subquery::OPEN): 0 to hold the rows of every one, as
/// before that plan.
pub(super) fn open_at_most<T>(most: usize, f: impl FnOnce() -> T) -> T {
    let was = crate::sql::exec::subquery::open::set(most);
    let given = f();
    crate::sql::exec::subquery::open::set(was);
    given
}

/// What [`run_both`] met on this thread.
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct Both {
    /// The runs that handed the rows of a subquery in `FROM` on, held against one that held
    /// them.
    pub(super) handed_on: u64,
    /// Those whose run that held them failed.
    pub(super) held_failed: u64,
    /// Those of them that ran.
    pub(super) ran_past: u64,
}

thread_local! {
    static BOTH: std::cell::Cell<Both> = const {
        std::cell::Cell::new(Both { handed_on: 0, held_failed: 0, ran_past: 0 })
    };
}

/// What [`run_both`] met on this thread so far.
pub(super) fn both() -> Both {
    BOTH.get()
}

/// `exec::run_held` of `plan`, which, where it is a query and hands the rows of a subquery in `FROM` on, is
/// held against a run of the same plan that holds the rows of every one
/// (`docs/sql-from-rows-plan.md`, section 6): the same rows in the same order wherever that
/// one runs. Where it fails, the other may run, an error in a row not reached.
#[track_caller]
pub(super) fn run_both(
    tx: &mut Tx<Sim>,
    plan: sql::Plan,
    factor: impl Into<exec::Factor>,
    budget: u64,
) -> Result<ResultSet, Error> {
    let factor = factor.into();
    // A query alone is run twice: a write would write twice.
    let query = matches!(
        plan.0,
        Node::Query { .. } | Node::Join { .. } | Node::Union(_)
    );
    let again = (query && format!("{:?}", plan.0).contains("Derived {"))
        .then(|| sql::Plan(plan.0.clone(), crate::sql::plan::Explain::No));
    exec::note::handed_on();
    let given = exec::run_held(tx, plan, factor, budget);
    if exec::note::handed_on() == 0 || !query {
        return given;
    }
    let again = again.expect("a plan that hands rows on holds a subquery in FROM");
    let held = open_at_most(0, || exec::run_held(tx, again, factor, budget));
    assert_eq!(exec::note::handed_on(), 0, "handed on under a limit of 0");
    let mut both = BOTH.get();
    both.handed_on += 1;
    match (&held, &given) {
        (Ok(held), Ok(given)) => assert_eq!(given.rows(), held.rows(), "handed on, not held"),
        (Ok(_), Err(err)) => panic!("rows handed on fail where they are held: {err:?}"),
        (Err(_), given) => {
            both.held_failed += 1;
            both.ran_past += u64::from(given.is_ok());
        }
    }
    BOTH.set(both);
    given
}

/// Asserts that `result` is [`Error::Unsupported`] for `what`, at `span`.
#[track_caller]
pub(super) fn assert_unsupported<T: std::fmt::Debug>(
    result: Result<T, Error>,
    what: &str,
    span: Option<Span>,
) {
    match result.unwrap_err() {
        Error::Unsupported { what: w, span: s } => assert_eq!((w, s), (what, span)),
        err => panic!("not unsupported: {err:?}"),
    }
}

/// Asserts that `result` is [`Error::Invalid`] for `what`, at `span`.
#[track_caller]
pub(super) fn assert_invalid<T: std::fmt::Debug>(result: Result<T, Error>, what: &str, span: Span) {
    match result.unwrap_err() {
        Error::Invalid { what: w, span: s } => assert_eq!((w, s), (what, span)),
        err => panic!("not invalid: {err:?}"),
    }
}

/// The model's error inside `result`'s [`Error::Db`].
#[track_caller]
pub(super) fn model_err<T: std::fmt::Debug>(result: Result<T, Error>) -> tables::Error {
    match result.unwrap_err() {
        Error::Db(crate::engine::Error::Model(inner)) => {
            *inner.downcast::<tables::Error>().unwrap()
        }
        err => panic!("not the model's error: {err:?}"),
    }
}

/// Makes, through the Rust API and in one commit, a table of each name, each with one
/// INTEGER column `a` and no index.
pub(super) fn make_tables(db: &Db<Sim>, names: &[&str]) {
    let columns = [Column::new("a", Type::Integer)];
    let mut tx = db.begin().unwrap();
    for name in names {
        tx.create_table(&TableDef {
            name,
            columns: &columns,
            indexes: &[] as &[Index],
        })
        .unwrap();
    }
    tx.commit().unwrap();
}

/// A transaction of `db` in which every table is analysed (`docs/sql-statistics-plan.md`,
/// section 12), for an oracle's share of statements planned with statistics: dropped,
/// never committed, so that the tables committed stay unanalysed, and the generator that
/// draws its share one of its own, so that the oracle's statements are drawn as before.
pub(super) fn analysed(db: &Db<Sim>) -> Tx<Sim> {
    let mut tx = db.begin().unwrap();
    run(&mut tx, "ANALYZE").unwrap();
    tx
}

/// The seed of an oracle's generator of the share it plans after `ANALYZE`: apart from its
/// own seed.
pub(super) const ANALYSED_SEED: u64 = 0x5747_4154;

/// The seed of an oracle's generator of the share it plans with every candidate made a
/// join (`docs/sql-subquery-joins-plan.md`, section 18): apart from its own seed, so that
/// its statements are drawn as before.
pub(super) const SUBJOINED_SEED: u64 = 0x5355_424a;

/// The seed of an oracle's generator of the share it plans with no section of
/// `docs/sql-heuristics-plan.md` on and runs as chosen at the factor of the table's length
/// (its section 13), where every statement would make it half again as long: apart from its
/// own seed, so that its statements are drawn as before.
pub(super) const TUNED_SEED: u64 = 0x5455_4e45;

/// `choices` with every candidate of a correlated subquery made a join
/// (`docs/sql-subquery-joins-plan.md`, section 3, `Weigh::Always`).
pub(super) fn subjoined(choices: &crate::sql::plan::Choices) -> crate::sql::plan::Choices {
    crate::sql::plan::Choices {
        weigh: Some(crate::sql::plan::Weigh::Always),
        ..choices.clone()
    }
}

/// Whether a rule of the subqueries made joins is among `fired`, `note::rules()`' counts.
pub(super) fn made_joins(fired: &[u64; crate::sql::exec::note::RULES]) -> bool {
    use crate::sql::exec::note::Rule;
    [Rule::SubSet, Rule::SubAnti, Rule::SubGrouped]
        .iter()
        .any(|r| fired[*r as usize] > 0)
}

/// Every table's name, read in a new transaction.
pub(super) fn table_names(db: &Db<Sim>) -> Vec<String> {
    db.begin().unwrap().tables().unwrap()
}

/// `choices` with a filter's conjuncts evaluated in the order written
/// (`docs/sql-filter-order-plan.md`, section 8): for a check against a reference that takes
/// them so, exactly.
pub(super) fn written(choices: &crate::sql::plan::Choices) -> crate::sql::plan::Choices {
    crate::sql::plan::Choices {
        filter_order: Some(crate::sql::plan::FilterOrder::Written),
        ..choices.clone()
    }
}

/// `prepared` run in `tx` with `params` as [`sql::execute`] runs it, but a filter's conjuncts
/// evaluated in the order written ([`written`]).
pub(super) fn execute_written(
    tx: &mut Tx<Sim>,
    prepared: &sql::Prepared,
    params: &Params,
) -> Result<ResultSet, Error> {
    let choices = written(&crate::sql::plan::Choices::default());
    let plan = sql::create_plan_with(tx, prepared, params, &choices)?;
    crate::sql::exec::run(tx, plan)
}

/// The plan of `text` in `tx`, a join planned by `choices`.
#[track_caller]
pub(super) fn plan_with(
    tx: &Tx<Sim>,
    text: &str,
    choices: &crate::sql::plan::Choices,
) -> crate::sql::Plan {
    let prepared = sql::prepare(text).unwrap();
    match sql::create_plan_with(tx, &prepared, &Params::new(), choices) {
        Ok(plan) => plan,
        Err(err) => panic!("{text}: {err:?}"),
    }
}

/// What `text` gives in `tx`, a join planned by `choices` and run with `factor` and
/// `budget`: its rows, or its error.
#[track_caller]
pub(super) fn rows_with(
    tx: &mut Tx<Sim>,
    text: &str,
    choices: &crate::sql::plan::Choices,
    factor: u64,
    budget: u64,
) -> Result<Vec<Vec<Value>>, Error> {
    let plan = plan_with(tx, text, choices);
    crate::sql::exec::run_held(tx, plan, factor, budget).map(|r| r.rows().to_vec())
}

/// The statements an oracle asserted each fact of `plan::known` of
/// (`docs/sql-planner-form-plan.md`, section 10): its result columns never NULL, a set of
/// them unique, one row at most, and the order of a grouping's rows; and the statements
/// checked, a fact known of them or none.
#[derive(Debug, Default)]
pub(super) struct Facts {
    pub(super) checked: usize,
    pub(super) not_null: usize,
    pub(super) unique: usize,
    pub(super) one_row: usize,
    pub(super) order: usize,
}

impl Facts {
    /// Panics where no statement of `oracle`'s was checked, or one of `wanted`, of `"not
    /// null"`, `"unique"`, `"one row"` and `"order"`, was asserted of none.
    #[track_caller]
    pub(super) fn require(&self, oracle: &str, wanted: &[&str]) {
        eprintln!("{oracle}: facts asserted of {self:?}");
        assert!(self.checked > 0, "{oracle}: no statement checked");
        for fact in wanted {
            let n = match *fact {
                "not null" => self.not_null,
                "unique" => self.unique,
                "one row" => self.one_row,
                "order" => self.order,
                other => panic!("no fact {other}"),
            };
            assert!(n > 0, "{oracle}: {fact} asserted of no statement: {self:?}");
        }
    }
}

/// Asserts what `plan::known` says of `text`, a query that gives `rows` (a statement of
/// any other kind is passed over; one that ran binds again, else this panics), noting in
/// `facts` the statements checked and those each
/// fact was asserted of: no NULL in a column never NULL; no two rows equal in a unique set,
/// by its collations, NULL equal to NULL; one row at most where it says so; and, where the
/// rows are in the order the statement gives them (`ordered`) and it has no `ORDER BY`,
/// the rows in the order it gives.
#[track_caller]
pub(super) fn check_known(
    tx: &Tx<Sim>,
    text: &str,
    rows: &[Vec<Value>],
    ordered: bool,
    facts: &mut Facts,
) {
    use crate::sql::expr::aggregate::Ordered;
    let prepared = sql::prepare(text).unwrap();
    let sqlparse::ast::Statement::Query(query) = &prepared.statement else {
        return;
    };
    let planned = crate::sql::plan::bound_of(tx, &prepared)
        .unwrap_or_else(|err| panic!("{text}: ran, and binds no more: {err:?}"));
    let known = crate::sql::plan::known::of(&planned.blocks);
    facts.checked += 1;
    let collations = tx.db().collations();
    if let Some(row) = rows.first() {
        assert_eq!(row.len(), known.not_null.len(), "{text}: {known:?}");
    }
    if !rows.is_empty() && known.not_null.contains(&true) {
        facts.not_null += 1;
        for row in rows {
            for (c, never) in known.not_null.iter().enumerate() {
                assert!(
                    !*never || row[c] != Value::Null,
                    "{text}: column {c} NULL: {known:?}"
                );
            }
        }
    }
    if rows.len() > 1 && !known.unique.is_empty() {
        facts.unique += 1;
        for set in &known.unique {
            let by: Vec<Option<String>> = set.iter().map(|(_, c)| c.clone()).collect();
            let mut keys: Vec<Ordered<'_>> = (rows.iter())
                .map(|r| {
                    Ordered::new(
                        set.iter().map(|(c, _)| r[*c].clone()).collect(),
                        &by,
                        collations,
                    )
                })
                .collect();
            keys.sort();
            for pair in keys.windows(2) {
                assert!(
                    pair[0] != pair[1],
                    "{text}: two rows equal in {set:?}: {:?}",
                    pair[0].values
                );
            }
        }
    }
    if known.one_row {
        facts.one_row += 1;
        assert!(rows.len() <= 1, "{text}: {} rows: {known:?}", rows.len());
    }
    if ordered && query.order_by.is_empty() && rows.len() > 1 && !known.order.is_empty() {
        facts.order += 1;
        let by: Vec<Option<String>> = known.order.iter().map(|(_, c)| c.clone()).collect();
        let keys: Vec<Ordered<'_>> = (rows.iter())
            .map(|r| {
                Ordered::new(
                    known.order.iter().map(|(c, _)| r[*c].clone()).collect(),
                    &by,
                    collations,
                )
            })
            .collect();
        for pair in keys.windows(2) {
            assert!(
                pair[0] <= pair[1],
                "{text}: out of order: {:?}, {:?}",
                pair[0].values,
                pair[1].values
            );
        }
    }
}

/// The subquery `bound` is, or holds at its top: a scalar's, an `EXISTS`'s or an `IN`'s.
#[track_caller]
pub(super) fn subquery_of(bound: &crate::sql::expr::Bound) -> &crate::sql::expr::Subquery {
    use crate::sql::expr::Bound;
    match bound {
        Bound::Scalar(s) | Bound::Exists(s) | Bound::InSubquery { subquery: s, .. } => s,
        other => panic!("a subquery: {other:?}"),
    }
}

/// `text`, a query of `SELECT`s that hold no subquery, with `conjunct` added to the
/// `WHERE` of its first `SELECT`, or given as its `WHERE` where it has none: for an
/// oracle's share planned with its subqueries made joins (`docs/sql-subquery-joins-plan.md`,
/// section 18).
pub(super) fn with_conjunct(text: &str, conjunct: &str) -> String {
    let arm_end = text.find(" UNION").unwrap_or(text.len());
    let arm = &text[..arm_end];
    let tail = [" GROUP BY ", " HAVING ", " ORDER BY ", " LIMIT "];
    let end_after = |from: usize| {
        (tail.iter())
            .filter_map(|e| arm[from..].find(e).map(|p| p + from))
            .min()
            .unwrap_or(arm.len())
    };
    match arm.find(" WHERE ") {
        Some(w) => {
            let end = end_after(w + 7);
            format!("{} AND {conjunct}{}", &text[..end], &text[end..])
        }
        None => {
            let from = arm.find(" FROM ").expect("a FROM") + 6;
            let end = end_after(from);
            format!("{} WHERE {conjunct}{}", &text[..end], &text[end..])
        }
    }
}

/// The share of an oracle's statements planned with their subqueries made joins
/// (`docs/sql-subquery-joins-plan.md`, section 18): `text` with `conjunct`, a correlated
/// subquery, added by [`with_conjunct`], planned as the reference
/// (every table scanned and held, the loops as written) and with every candidate made a
/// join, the loops as written and as chosen, at a factor of 0, of `WALK_FACTOR` and of
/// `u64::MAX`, the statement's sources given `lengths` where given (so that a set read first
/// costs less): the same rows, in the same sequence where `sequence`, wherever the
/// reference runs, and as chosen wherever both run (section 16). Whether a rule of the
/// subqueries made joins fired.
#[track_caller]
pub(super) fn subjoined_share(
    tx: &mut Tx<Sim>,
    text: &str,
    conjunct: &str,
    sequence: bool,
    lengths: Option<&[u64]>,
) -> bool {
    use crate::sql::exec::{self, WALK_FACTOR, note};
    use crate::sql::plan::{Choices, LoopOrder, Reads};
    let text = with_conjunct(text, conjunct);
    let Ok(prepared) = sql::prepare(&text) else {
        return false;
    };
    let reference = Choices {
        order: LoopOrder::Written,
        reads: Reads::Held,
        ..Choices::default()
    };
    let plan = |tx: &Tx<Sim>, choices: &Choices| {
        sql::create_plan_with(tx, &prepared, &Params::new(), choices)
            .unwrap_or_else(|e| panic!("{text}: {e:?}"))
    };
    let want = exec::run(tx, plan(tx, &reference)).map(|r| r.rows().to_vec());
    let joins = subjoined(&Choices {
        lengths: lengths.map(<[u64]>::to_vec),
        ..Choices::default()
    });
    let written = subjoined(&Choices {
        order: LoopOrder::Written,
        ..Choices::default()
    });
    let fired = made_joins(&note::rules_after(|| check_text(&plan(tx, &joins))));
    for (choices, factor) in [&written, &joins]
        .into_iter()
        .flat_map(|c| [0, WALK_FACTOR, u64::MAX].map(|f| (c, f)))
    {
        let got = exec::run_with(tx, plan(tx, choices), factor).map(|r| r.rows().to_vec());
        let chosen = choices.order == LoopOrder::Chosen;
        match (&want, &got) {
            (Ok(_), Err(_)) if chosen => {}
            (Ok(want), Ok(got)) if sequence => assert_eq!(got, want, "{text} at {factor}"),
            (Ok(want), Ok(got)) => {
                let sorted = |rows: &[Vec<Value>]| {
                    let mut all: Vec<String> = rows.iter().map(|r| format!("{r:?}")).collect();
                    all.sort();
                    all
                };
                assert_eq!(sorted(got), sorted(want), "{text} at {factor}");
            }
            (Ok(_), Err(err)) => {
                panic!("{text} at {factor}: failed where the reference ran: {err:?}")
            }
            (Err(_), _) => {}
        }
    }
    fired
}

/// The rows of `text` in `tx` planned under `Rewrites::Merges`, its subqueries run for each
/// row as before the subquery-joins plan (`docs/sql-subquery-joins-plan.md`, section 18):
/// for the tests that count a subquery's runs or read its plan as run.
#[track_caller]
pub(super) fn query_runs(tx: &mut Tx<Sim>, text: &str) -> Vec<Vec<Value>> {
    let merges = crate::sql::plan::Choices {
        rewrites: crate::sql::plan::Rewrites::Merges,
        ..crate::sql::plan::Choices::default()
    };
    let plan = plan_with(tx, text, &merges);
    crate::sql::exec::run(tx, plan)
        .unwrap_or_else(|e| panic!("{text}: {e:?}"))
        .rows()
        .to_vec()
}
