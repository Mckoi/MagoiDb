//! The planner in two halves (`docs/sql-planner-form-plan.md`, sections 4 to 6 and 13): a
//! statement of each path bound and its blocks read (the sources and their starts, each
//! conjunct with the `ON` it came from and the sources it reads, the grouping, the tail,
//! a compound's arms and which read in row id order); a correlated `EXISTS`, `IN` and
//! scalar subquery bound, their correlating conjunct a comparison with a captured value,
//! and finished, a made read's template; a subquery in `FROM` bound and finished; an
//! alias of a subquery named three times, its lengths read once; a row subquery's columns
//! sharing one plan; a subquery, and a row subquery, capturing an alias that holds a
//! subquery or a row subquery, the copy the item's plan; a subquery's join read with a subquery's choices, not the statement's; and an
//! `EXISTS` whose sort keys still shape its read.

use std::sync::Arc;

use super::sub_names::setup;
use super::support::{Sim, plan_with, query, run, setup_tables, subquery_of};
use crate::engine::Engine;
use crate::model::tables::{Db, Tx, Value};
use crate::sql::exec::note;
use crate::sql::expr::{Bound, Capture, CompareOp, RowColumn, RowForm};
use crate::sql::plan::block::{Block, Blocks};
use crate::sql::plan::join::Joined;
use crate::sql::plan::{
    self, Access, Choices, Ids, LoopOrder, Node, Reading, Rewrites, Source, Window,
};
use crate::sql::{self, Params};
use crate::test_support::SimCluster;

/// The text of the plan the planner gave each statement [`halves`] reads at `5dcec8c`,
/// before it was cut in two, through the `sql` binary of that commit on these tables:
/// what the read half of the bound blocks must give with stage 1's rewrites alone
/// (`Rewrites::Conditions`), the proofs of `docs/sql-proofs-plan.md` left out.
const AT_HEAD: [(&str, &str); 12] = [
    (
        "SELECT x, name FROM a WHERE x > 1 AND name = 'ann' ORDER BY x LIMIT 2",
        r#"limit 2
  sort x
    scan a
      filter: x > 1 AND name COLLATE binary = 'ann'
output: x INTEGER = x, name TEXT = name"#,
    ),
    (
        "SELECT x, count(*) FROM a WHERE id > 0 GROUP BY x HAVING count(*) > 1",
        r#"having count(*) > 1
  group by x
    aggregates: count(*), count(*)
    search a
      index a_pkey: id > 0
      ids: sorted
output: x INTEGER = x, "count(*)" INTEGER = count(*)"#,
    ),
    (
        "SELECT DISTINCT name FROM b",
        r#"distinct by name COLLATE nocase
  scan b
output: name TEXT = name"#,
    ),
    (
        "SELECT a.x, b.y FROM a JOIN b ON b.a_id = a.id AND b.y > 1 LEFT JOIN c ON c.id = b.id WHERE a.x > 0 ORDER BY b.y",
        r#"sort b.y
  join
    scan a
      filter: a.x > 0
    lookup b
      index b_a, for each outer row: a_id = a.id
      filter: b.y > 1
    fill with NULLs
      hold c
        joining: c.id = b.id
output: x INTEGER = a.x, y INTEGER = b.y"#,
    ),
    (
        "SELECT a.x, count(*) FROM a, b WHERE b.a_id = a.id GROUP BY a.x",
        r#"group by a.x
  aggregates: count(*)
  join
    scan a
    hold b
      joining: b.a_id = a.id
output: x INTEGER = a.x, "count(*)" INTEGER = count(*)"#,
    ),
    (
        "SELECT x FROM a WHERE x > 1 UNION SELECT y FROM b WHERE a_id = 1 UNION ALL SELECT a.x FROM a JOIN c ON c.id = a.id UNION ALL SELECT count(*) FROM c UNION ALL SELECT DISTINCT z FROM c ORDER BY x",
        r#"sort x
  union, arms 1 to 2 given once
    arm 1
      scan a
        filter: x > 1
      output: x INTEGER = x
    arm 2
      search b
        index b_a: a_id = 1
        ids: sorted
      output: y INTEGER = y
    arm 3
      join
        scan a
        hold c
          joining: c.id = a.id
      output: x INTEGER = a.x
    arm 4
      group
        aggregates: count(*)
        scan c
      output: "count(*)" INTEGER = count(*)
    arm 5
      distinct
        scan c
      output: z INTEGER = z
output: x INTEGER"#,
    ),
    (
        "SELECT id FROM a WHERE EXISTS (SELECT 1 FROM b WHERE b.a_id = a.id AND b.y > 15)",
        r#"scan a
  filter: EXISTS (subquery 0)
    subquery 0, run for each row
      search b
        index b_a, made when the read opens: a_id = outer(id)
        filter: y > 15
output: id INTEGER = id"#,
    ),
    (
        "SELECT id FROM a WHERE x IN (SELECT y FROM b WHERE b.a_id = a.id)",
        r#"scan a
  filter: x IN (subquery 0)
    subquery 0, run for each row
      search b
        index b_a, made when the read opens: a_id = outer(id)
      output: y INTEGER = y
output: id INTEGER = id"#,
    ),
    (
        "SELECT (SELECT max(y) FROM b WHERE b.a_id = a.id) FROM a",
        r#"scan a
output: "(SELECT max(y) FROM b WHERE b.a_id = a.id)" INTEGER = (subquery 0)
  subquery 0, run for each row
    group
      aggregates: max(y)
      shows: the row of max(y)
      search b
        index b_a, made when the read opens: a_id = outer(id)
        ids: sorted
    output: "max(y)" INTEGER = max(y)"#,
    ),
    (
        "SELECT d.y FROM (SELECT y FROM b WHERE y > 100) AS d WHERE d.y < 400 ORDER BY d.y",
        r#"sort y
  scan (subquery 0) AS d
    subquery 0, in FROM, run once, its rows read as they are made
      search b
        index b_y: y > 100
      output: y INTEGER = y
    filter: y < 400
output: y INTEGER = y"#,
    ),
    (
        "SELECT x FROM a WHERE EXISTS (SELECT 1 FROM b WHERE a_id = 1 ORDER BY y)",
        r#"scan a
  filter: EXISTS (subquery 0)
    subquery 0, run at most once
      search b
        index b_a: a_id = 1
        ids: sorted
output: x INTEGER = x"#,
    ),
    (
        "SELECT x FROM a WHERE EXISTS (SELECT 1 FROM b ORDER BY y LIMIT 1)",
        r#"scan a
  filter: EXISTS (subquery 0)
    subquery 0, run at most once
      limit 1
        search b
          index b_y: all
          ids: index order
output: x INTEGER = x"#,
    ),
];

/// The text the planner gave `text` at `5dcec8c`.
fn at_head(text: &str) -> &'static str {
    match AT_HEAD.iter().find(|(statement, _)| *statement == text) {
        Some((_, plan)) => plan,
        None => panic!("no text of {text} at 5dcec8c"),
    }
}

/// `text`, a query, bound, and its blocks read, and the plan the planner makes of it whole.
/// The blocks read alone give the plan of the statement, whose text is the one the planner
/// gave before it was cut ([`AT_HEAD`]).
#[track_caller]
fn halves(tx: &Tx<Sim>, text: &str) -> (Blocks, Node, Node) {
    let prepared = sql::prepare(text).unwrap();
    let planned = plan::bound_of(tx, &prepared).unwrap();
    let blocks = planned.blocks;
    let read = plan::read_of(tx, &prepared, blocks.clone(), &stage_1()).unwrap();
    let whole = sql::create_plan_with(tx, &prepared, &Params::new(), &stage_1())
        .unwrap()
        .0;
    assert_eq!(
        crate::sql::explain::lines(&read, false).join(
            "
"
        ),
        at_head(text),
        "{text}"
    );
    (blocks, read, whole)
}

/// Stage 1's rewrites alone: a plan as it was before the proofs, and before the heuristics
/// plan (`docs/sql-heuristics-plan.md`, section 13), whose step 6 breaks a tie of the loops
/// of `several_sources_bound`'s join that groups the other way, and before the new-reads plan
/// (`docs/sql-new-reads-plan.md`), whose key makes the other loops of that join the cheaper,
/// and a filter's conjuncts in the order written (`docs/sql-filter-order-plan.md`).
fn stage_1() -> Choices {
    Choices {
        rewrites: Rewrites::Conditions,
        tuning: Some(crate::sql::plan::Tuning::NONE),
        new_reads: Some(crate::sql::plan::NewReads::NONE),
        filter_order: Some(crate::sql::plan::FilterOrder::Written),
        ..Choices::default()
    }
}

/// The block of `blocks`, one.
fn one(blocks: &Blocks) -> &Block {
    match blocks {
        Blocks::One(block) => block,
        Blocks::Compound(_) => panic!("one block: {blocks:?}"),
    }
}

/// The tables of the database the tests read: `sub_names`', with an index on `b.a_id` and
/// one on `b.y`.
fn tables(name: &str) -> (SimCluster, Engine<Sim>, Db<Sim>) {
    let (c, engine, db) = setup_tables(name);
    let mut tx = db.begin().unwrap();
    setup(&mut tx);
    run(&mut tx, "CREATE INDEX b_a ON b (a_id)").unwrap();
    run(&mut tx, "CREATE INDEX b_y ON b (y)").unwrap();
    tx.commit().unwrap();
    (c, engine, db)
}

#[test]
fn one_source_bound() {
    let (_c, _magoi, db) = tables("sql_block_one");
    let tx = db.begin().unwrap();
    let text = "SELECT x, name FROM a WHERE x > 1 AND name = 'ann' ORDER BY x LIMIT 2";
    let (blocks, read, whole) = halves(&tx, text);
    let block = one(&blocks);
    assert_eq!(block.sources.len(), 1);
    assert_eq!(block.sources[0].name(), "a");
    assert_eq!(
        (block.starts.as_slice(), block.joined.as_slice()),
        (&[0][..], &[Joined::First][..])
    );
    // The `WHERE` split at its `AND`, each conjunct the `WHERE`'s, reading the one source.
    assert_eq!(block.conjuncts.len(), 2);
    for c in &block.conjuncts {
        assert_eq!((c.on, c.reads.as_slice()), (None, &[0][..]));
        assert!(!c.inferred);
    }
    assert!(matches!(
        &block.conjuncts[0].bound,
        Bound::Compare { op: CompareOp::Gt, left, .. } if **left == Bound::Column(1)
    ));
    let names: Vec<&str> = block.output.iter().map(|o| o.name.as_str()).collect();
    assert_eq!(names, ["x", "name"]);
    assert!(block.group.is_none() && block.distinct.is_none() && !block.by_row_id);
    assert_eq!(block.order.len(), 1);
    assert_eq!(block.order[0].value, Bound::Column(1));
    assert_eq!(
        block.window,
        Some(Window {
            offset: 0,
            count: 2
        })
    );
    // The read half gives the plan the planner makes.
    assert_eq!(read, whole);
    // A grouping: its keys, its aggregates and its `HAVING`, bound; its `WHERE` a conjunct.
    let text = "SELECT x, count(*) FROM a WHERE id > 0 GROUP BY x HAVING count(*) > 1";
    let (blocks, read, whole) = halves(&tx, text);
    let block = one(&blocks);
    let group = block.group.as_ref().expect("a grouping");
    // `count(*)` written twice, two aggregates.
    assert_eq!((group.keys.len(), group.aggregates.len()), (1, 2));
    assert!(group.having.is_some());
    assert_eq!(block.conjuncts.len(), 1);
    assert_eq!(read, whole);
    // A `SELECT DISTINCT`, with no `WHERE`: no conjunct.
    let (blocks, read, whole) = halves(&tx, "SELECT DISTINCT name FROM b");
    let block = one(&blocks);
    assert!(block.distinct.is_some() && block.conjuncts.is_empty());
    assert_eq!(read, whole);
}

#[test]
fn several_sources_bound() {
    let (_c, _magoi, db) = tables("sql_block_joins");
    let tx = db.begin().unwrap();
    let text = "SELECT a.x, b.y FROM a JOIN b ON b.a_id = a.id AND b.y > 1 \
                LEFT JOIN c ON c.id = b.id WHERE a.x > 0 ORDER BY b.y";
    let (blocks, read, whole) = halves(&tx, text);
    let block = one(&blocks);
    let names: Vec<&str> = block.sources.iter().map(Source::name).collect();
    assert_eq!(names, ["a", "b", "c"]);
    // `a` has three columns and `b` four.
    assert_eq!(block.starts, [0, 3, 7]);
    assert_eq!(block.joined, [Joined::First, Joined::Inner, Joined::Left]);
    let places: Vec<(Option<usize>, Vec<usize>)> = (block.conjuncts.iter())
        .map(|c| (c.on, c.reads.clone()))
        .collect();
    assert_eq!(
        places,
        [
            (Some(1), vec![0, 1]),
            (Some(1), vec![1]),
            (Some(2), vec![1, 2]),
            (None, vec![0]),
        ]
    );
    assert_eq!(block.order.len(), 1);
    assert!(matches!(read, Node::Join { .. }));
    assert_eq!(read, whole);
    // A join that groups: its tail as one source's.
    let text = "SELECT a.x, count(*) FROM a, b WHERE b.a_id = a.id GROUP BY a.x";
    let (blocks, read, whole) = halves(&tx, text);
    let block = one(&blocks);
    assert_eq!(block.joined, [Joined::First, Joined::Comma]);
    assert!(block.group.is_some());
    assert_eq!(block.conjuncts.len(), 1);
    assert_eq!(read, whole);
}

#[test]
fn compounds_bound() {
    let (_c, _magoi, db) = tables("sql_block_compounds");
    let tx = db.begin().unwrap();
    let text = "SELECT x FROM a WHERE x > 1 UNION SELECT y FROM b WHERE a_id = 1 \
                UNION ALL SELECT a.x FROM a JOIN c ON c.id = a.id \
                UNION ALL SELECT count(*) FROM c UNION ALL SELECT DISTINCT z FROM c ORDER BY x";
    let (blocks, read, whole) = halves(&tx, text);
    let Blocks::Compound(compound) = &blocks else {
        panic!("a compound: {blocks:?}");
    };
    // Each arm a block with no tail; the plain ones on one table read in row id order.
    let marks: Vec<bool> = compound.arms.iter().map(|a| a.by_row_id).collect();
    assert_eq!(marks, [true, true, false, false, false]);
    for arm in &compound.arms {
        assert!(arm.order.is_empty() && arm.window.is_none());
    }
    assert_eq!(compound.once, 2);
    assert_eq!(compound.order.len(), 1);
    assert_eq!(read, whole);
    // The second arm's index read is in row id order, as `by_row_id` says.
    let Node::Union(union) = &read else {
        panic!("a compound: {read:?}");
    };
    let Node::Query { access, .. } = &union.arms[1] else {
        panic!("an arm on one table: {:?}", union.arms[1]);
    };
    assert!(
        matches!(
            access,
            Access::Index {
                ids: Ids::Sorted,
                ..
            }
        ),
        "{access:?}"
    );
}

#[test]
fn correlated_subqueries_bound_then_finished() {
    let (_c, _magoi, db) = tables("sql_block_correlated");
    let tx = db.begin().unwrap();
    for (text, at) in [
        (
            "SELECT id FROM a WHERE EXISTS (SELECT 1 FROM b WHERE b.a_id = a.id AND b.y > 15)",
            "conjunct",
        ),
        (
            "SELECT id FROM a WHERE x IN (SELECT y FROM b WHERE b.a_id = a.id)",
            "conjunct",
        ),
        (
            "SELECT (SELECT max(y) FROM b WHERE b.a_id = a.id) FROM a",
            "item",
        ),
    ] {
        let (blocks, read, whole) = halves(&tx, text);
        let block = one(&blocks);
        let held = match at {
            "conjunct" => &block.conjuncts[0].bound,
            _ => &block.output[0].value,
        };
        // Bound: its blocks held, its plan not made, its correlating conjunct a comparison
        // of its column with a captured value, which is the outer row's `a.id`.
        let sub = subquery_of(held);
        assert_eq!(sub.node, Node::Nothing, "{text}");
        assert_eq!(sub.captures, [Capture::Column(0)], "{text}");
        let inner = one(sub.bound.as_ref().expect("bound"));
        assert!(
            matches!(
                &inner.conjuncts[0].bound,
                Bound::Compare { op: CompareOp::Eq, left, right, .. }
                    if **left == Bound::Column(1) && **right == Bound::Outer(0)
            ),
            "{text}: {inner:?}"
        );
        // Finished: its plan made, its block dropped; the conjunct a made read's template.
        assert_eq!(read, whole, "{text}");
        let finished = match (&read, at) {
            (
                Node::Query {
                    filter: Some(f), ..
                },
                "conjunct",
            ) => subquery_of(f),
            (Node::Query { output, .. }, _) => subquery_of(&output[0].value),
            _ => panic!("{read:?}"),
        };
        assert!(finished.bound.is_none(), "{text}");
        let Node::Query {
            access: Access::Made { index, values, .. },
            ..
        } = &finished.node
        else {
            panic!("{text}: a made read: {:?}", finished.node);
        };
        assert_eq!((index.as_str(), values.len()), ("b_a", 1), "{text}");
        // A finished plan's `Debug` form shows no block.
        assert!(!format!("{whole:?}").contains("bound"), "{text}");
    }
}

#[test]
fn a_subquery_in_from_bound_then_finished() {
    let (_c, _magoi, db) = tables("sql_block_derived");
    let mut tx = db.begin().unwrap();
    let text = "SELECT d.y FROM (SELECT y FROM b WHERE y > 100) AS d WHERE d.y < 400 ORDER BY d.y";
    let (blocks, read, whole) = halves(&tx, text);
    let Source::Derived(derived) = &one(&blocks).sources[0] else {
        panic!("a subquery in FROM: {blocks:?}");
    };
    assert_eq!(derived.node, Node::Nothing);
    assert!(matches!(&derived.bound, Some(Blocks::One(_))));
    assert_eq!(derived.columns.len(), 1);
    assert_eq!(read, whole);
    let Node::Query {
        source: Source::Derived(derived),
        ..
    } = &read
    else {
        panic!("{read:?}");
    };
    assert!(derived.bound.is_none() && matches!(derived.node, Node::Query { .. }));
    assert_eq!(
        query(&mut tx, text),
        [vec![Value::Integer(200)], vec![Value::Integer(300)]]
    );
}

#[test]
fn an_aliased_subquery_read_once() {
    let (_c, _magoi, db) = tables("sql_block_copies");
    let mut tx = db.begin().unwrap();
    // The alias of a join named in the `WHERE` and the sort key: three copies, one number.
    let text = "SELECT (SELECT count(*) FROM b JOIN c ON c.id = b.id) AS k FROM a \
                WHERE k > 0 ORDER BY k";
    note::lengths();
    let prepared = sql::prepare(text).unwrap();
    let plan = sql::create_plan(&tx, &prepared, &Params::new()).unwrap();
    // Both tables' lengths, once.
    assert_eq!(note::lengths(), 2);
    let Node::Query {
        filter: Some(filter),
        output,
        order,
        ..
    } = &plan.0
    else {
        panic!("{plan:?}");
    };
    let Bound::Compare { left, .. } = filter else {
        panic!("{filter:?}");
    };
    let copies = [
        subquery_of(&output[0].value),
        subquery_of(left),
        subquery_of(&order[0].value),
    ];
    for copy in copies {
        assert_eq!(copy.id, copies[0].id);
        assert_eq!(copy.node, copies[0].node);
        assert!(copy.bound.is_none() && matches!(copy.node, Node::Join { .. }));
    }
    assert_eq!(query(&mut tx, text), vec![vec![Value::Integer(2)]; 3]);
}

#[test]
fn a_captured_alias_holding_a_subquery() {
    let (_c, _magoi, db) = tables("sql_block_alias_capture");
    let mut tx = db.begin().unwrap();
    // The alias's value, a subquery, is copied into the capture of the `EXISTS`: the walk
    // reaches it there, and the copy takes the item's plan.
    let text = "SELECT (SELECT max(y) FROM b) AS m FROM a \
                WHERE EXISTS (SELECT 1 FROM c WHERE c.z * 50 < m)";
    let prepared = sql::prepare(text).unwrap();
    let plan = sql::create_plan(&tx, &prepared, &Params::new()).unwrap();
    let Node::Query {
        filter: Some(filter),
        output,
        ..
    } = &plan.0
    else {
        panic!("{plan:?}");
    };
    let item = subquery_of(&output[0].value);
    let [Capture::Alias(value)] = subquery_of(filter).captures.as_slice() else {
        panic!("an alias captured: {filter:?}");
    };
    let copy = subquery_of(value);
    assert_eq!(copy.id, item.id);
    assert!(copy.bound.is_none() && matches!(copy.node, Node::Query { .. }));
    assert_eq!(copy.node, item.node);
    assert!(plan::block::is_finished(&plan.0));
    assert_eq!(query(&mut tx, text), vec![vec![Value::Integer(400)]; 3]);
}

#[test]
fn a_subquery_read_with_a_subquerys_choices() {
    let (_c, _magoi, db) = tables("sql_block_choices");
    let tx = db.begin().unwrap();
    // The statement's order and lengths given are its own join's: the subquery's join of
    // three tables reads its lengths and chooses its order (section 5).
    let choices = Choices {
        order: LoopOrder::Given(vec![1, 0]),
        lengths: Some(vec![10, 1_000]),
        ..Choices::default()
    };
    let text = "SELECT a.id FROM a JOIN b ON b.a_id = a.id \
                WHERE EXISTS (SELECT 1 FROM c JOIN e ON e.id = c.id JOIN b ON b.id = c.id)";
    note::lengths();
    let plan = plan_with(&tx, text, &choices);
    assert_eq!(note::lengths(), 3);
    let Node::Join { steps, .. } = &plan.0 else {
        panic!("{plan:?}");
    };
    assert_eq!(steps[0].source.name(), "b");
    let Some(filter) = (steps.iter()).find_map(|s| match &s.read {
        Reading::Held {
            filter, joining, ..
        } => filter.clone().or(joining.clone()),
        Reading::Lookup {
            filter, joining, ..
        } => filter.clone().or(joining.clone()),
    }) else {
        panic!("the EXISTS at a step: {plan:?}");
    };
    let Node::Join { steps, .. } = &subquery_of(&filter).node else {
        panic!("a join: {filter:?}");
    };
    assert_eq!(steps.len(), 3);
}

/// The columns of row subqueries in `bound`, by a walk of its forms.
fn row_columns(bound: &Bound) -> Vec<&RowColumn> {
    let mut found = Vec::new();
    let mut stack = vec![bound];
    while let Some(b) = stack.pop() {
        if let Bound::Row(form) = b
            && let RowForm::Element(element) = &**form
        {
            found.push(element);
        }
        b.parts(&mut stack);
    }
    found
}

#[test]
fn a_row_subquerys_columns_share_one_plan() {
    let (_c, _magoi, db) = tables("sql_block_rows");
    let mut tx = db.begin().unwrap();
    let text = "SELECT id FROM a WHERE (x, id) = (SELECT y / 10, id FROM b WHERE b.id = 1)";
    let prepared = sql::prepare(text).unwrap();
    let plan = sql::create_plan(&tx, &prepared, &Params::new()).unwrap();
    let Node::Query {
        filter: Some(filter),
        ..
    } = &plan.0
    else {
        panic!("{plan:?}");
    };
    let columns = row_columns(filter);
    assert_eq!(columns.len(), 2);
    assert!(Arc::ptr_eq(&columns[0].subquery, &columns[1].subquery));
    assert!(columns[0].subquery.bound.is_none());
    assert!(matches!(columns[0].subquery.node, Node::Query { .. }));
    assert_eq!(query(&mut tx, text), [vec![Value::Integer(1)]]);
    // A row subquery that captures an alias whose value holds a subquery: the alias's
    // subquery is read once, for the item and for the capture.
    let text = "SELECT (SELECT max(y) FROM b) AS m FROM a \
                WHERE (id, x) = (SELECT id, z FROM c WHERE c.z * 50 < m)";
    let written = "SELECT 400 FROM a WHERE (id, x) = (SELECT id, z FROM c WHERE c.z * 50 < 400)";
    run(&mut tx, "UPDATE a SET x = 7 WHERE id = 1").unwrap();
    assert_eq!(query(&mut tx, text), query(&mut tx, written));
    assert_eq!(query(&mut tx, text), [vec![Value::Integer(400)]]);
    let plan = sql::create_plan(&tx, &sql::prepare(text).unwrap(), &Params::new()).unwrap();
    let Node::Query {
        filter: Some(filter),
        output,
        ..
    } = &plan.0
    else {
        panic!("{plan:?}");
    };
    let row = row_columns(filter)[0].subquery.clone();
    let [Capture::Alias(value)] = row.captures.as_slice() else {
        panic!("an alias captured: {row:?}");
    };
    let (copy, item) = (subquery_of(value), subquery_of(&output[0].value));
    assert_eq!(copy.id, item.id);
    assert!(copy.bound.is_none() && copy.node == item.node);
    // A row subquery that captures an alias whose value holds a row subquery: the alias's
    // row subquery, met again in the capture, is the item's, one plan by its number.
    let text = "SELECT (x, id) = (SELECT y / 10, id FROM b WHERE b.id = 1) AS k FROM a                 WHERE (id, x) = (SELECT id, z FROM c WHERE (c.z > 7) = k)";
    let plan = sql::create_plan(&tx, &sql::prepare(text).unwrap(), &Params::new()).unwrap();
    let Node::Query {
        filter: Some(filter),
        output,
        ..
    } = &plan.0
    else {
        panic!("{plan:?}");
    };
    let row = row_columns(filter)[0].subquery.clone();
    let [Capture::Alias(value)] = row.captures.as_slice() else {
        panic!("an alias captured: {row:?}");
    };
    let in_capture = row_columns(value);
    let in_item = row_columns(&output[0].value);
    assert_eq!((in_capture.len(), in_item.len()), (2, 2));
    for element in in_capture.iter().chain(&in_item) {
        assert!(Arc::ptr_eq(&element.subquery, &in_item[0].subquery));
    }
    assert!(in_item[0].subquery.bound.is_none());
    assert!(plan::block::is_finished(&plan.0));
    assert_eq!(query(&mut tx, text), [vec![Value::Boolean(false)]]);
}

/// An `EXISTS`'s sort keys: with stage 1's rewrites alone, left out once the read is
/// chosen, which they shape (the planner-form plan's departure, step 4); with the proofs,
/// left out before it (`docs/sql-proofs-plan.md`, section 9), so that its read asks
/// nothing of its ids, and with a `LIMIT` no index is read for the order.
#[test]
fn an_exists_sort_keys_go_before_its_read() {
    let (_c, _magoi, db) = tables("sql_block_exists");
    let tx = db.begin().unwrap();
    // Stage 1 alone: an index read sorted for the keys, and one in the index's order for
    // keys and a `LIMIT` it holds.
    for (text, ids) in [
        (
            "SELECT x FROM a WHERE EXISTS (SELECT 1 FROM b WHERE a_id = 1 ORDER BY y)",
            Ids::Sorted,
        ),
        (
            "SELECT x FROM a WHERE EXISTS (SELECT 1 FROM b ORDER BY y LIMIT 1)",
            Ids::InIndexOrder,
        ),
    ] {
        let (blocks, read, whole) = halves(&tx, text);
        // Bound: its keys and its items still there.
        let sub = subquery_of(&one(&blocks).conjuncts[0].bound);
        let inner = one(sub.bound.as_ref().expect("bound"));
        assert_eq!((inner.order.len(), inner.output.len()), (1, 1), "{text}");
        assert_eq!(read, whole, "{text}");
        let Node::Query {
            filter: Some(filter),
            ..
        } = &read
        else {
            panic!("{read:?}");
        };
        let Node::Query {
            access: Access::Index { ids: got, .. },
            output,
            order,
            ..
        } = &subquery_of(filter).node
        else {
            panic!("{text}: an index read");
        };
        assert_eq!(*got, ids, "{text}");
        assert!(output.is_empty() && order.is_empty(), "{text}");
    }
    // The proofs: the keys gone before the read, its ids asked nothing, or, with a
    // `LIMIT` alone, the rows of lowest id; and no index read for the order.
    for (text, access) in [
        (
            "SELECT x FROM a WHERE EXISTS (SELECT 1 FROM b WHERE a_id = 1 ORDER BY y)",
            Some(Ids::Any),
        ),
        (
            "SELECT x FROM a WHERE EXISTS (SELECT 1 FROM b ORDER BY y LIMIT 1)",
            None,
        ),
    ] {
        let prepared = sql::prepare(text).unwrap();
        let plan = sql::create_plan(&tx, &prepared, &Params::new()).unwrap().0;
        let Node::Query {
            filter: Some(filter),
            ..
        } = &plan
        else {
            panic!("{plan:?}");
        };
        let Node::Query {
            access: got,
            output,
            order,
            ..
        } = &subquery_of(filter).node
        else {
            panic!("{text}: a query");
        };
        match (got, access) {
            (Access::Index { ids, .. }, Some(want)) => assert_eq!(*ids, want, "{text}"),
            (Access::Scan, None) => {}
            other => panic!("{text}: {other:?}"),
        }
        assert!(output.is_empty() && order.is_empty(), "{text}");
    }
}
