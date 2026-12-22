//! The stack (`docs/sql-expressions-plan.md`, sections 12 and 15, `depth`): the
//! tallest trees the parser gives that pass the types, each planned, run, formatted
//! with `{:?}` and `{:#?}`, cloned, compared and dropped, on a thread of 1 MiB. The
//! binder, the evaluator and the derived traits of `Bound` all recurse on the
//! expression, whose height the parser bounds at 128. The writes take the same
//! expressions, as values, assignments, `WHERE`s and source queries; and a tail
//! (`docs/sql-order-limit-plan.md`, section 16) as a sort key, a `LIMIT` and an
//! `OFFSET`, of a query, a write and a source query. Calls (`docs/sql-functions-plan.md`,
//! section 13) nested as deep as the parser takes, as a call's argument and as each
//! operand of a `LIKE`, and the tallest TEXT expressions as a `LIKE`'s value, pattern
//! and escape. Compounds (`docs/sql-union-plan.md`, section 8) as subqueries nested,
//! with the tallest expressions in a second arm and a sort key, and a chain of 2,000
//! arms. The text of each plan is written (`docs/sql-explain-plan.md`, section 10), and
//! then, on the same thread, each statement run under `EXPLAIN` through `execute`. Then
//! each query bound alone (`docs/sql-planner-form-plan.md`, section 12): what is known of
//! its rows, through its subqueries in `FROM`, and each of its block's expressions moved,
//! the grouping's too. The proofs' shapes (`docs/sql-proofs-plan.md`, section 18), on `k`,
//! a table with a key, among them; and the merges' (`docs/sql-from-merge-plan.md`, section
//! 14). Then the counts plan's shapes, counted, and again with every table analysed
//! (`docs/sql-statistics-plan.md`, section 11), and the later plans' own. Last, an
//! `ALTER TABLE ... ADD` whose `DEFAULT` is the deepest constant expression the parser
//! takes (`docs/sql-alter-table-plan.md`, section 11), under `EXPLAIN` and then run.
//!
//! The margin, as measured (the plan's Implementation notes, step 7), is in
//! `.claude/rules/sql.md`.

use super::support::{Sim, setup_tables};
use crate::model::tables::{Tx, Value};
use crate::sql::{self, Params};

/// The stack the test runs on, in KiB: 1,024, or `SQL_DEPTH_STACK_KIB` to measure
/// the margin (`SQL_DEPTH_STACK_KIB=448 cargo test -p magoidb the_tallest_trees`).
fn stack() -> usize {
    let kib = std::env::var("SQL_DEPTH_STACK_KIB")
        .ok()
        .and_then(|k| k.parse().ok())
        .unwrap_or(1024);
    kib * 1024
}

/// The largest `n` up to `max` for which `make(n)` parses, and its text.
fn tallest(max: usize, make: impl Fn(usize) -> String) -> (usize, String) {
    (1..=max)
        .rev()
        .map(|n| (n, make(n)))
        .find(|(_, text)| sqlparse::parse(text).is_ok())
        .expect("one parses")
}

/// The statements: each shape at the tallest the parser takes.
fn statements() -> Vec<(&'static str, usize, String)> {
    let mut out = Vec::new();
    let (n, text) = tallest(200, |n| format!("SELECT i{} FROM t", " + i".repeat(n)));
    out.push(("a chain of `+`", n, text));
    let (n, text) = tallest(200, |n| {
        format!("SELECT o FROM t WHERE o{}", " BETWEEN o AND o".repeat(n))
    });
    out.push(("a chain of BETWEEN", n, text));
    let (n, text) = tallest(200, |n| {
        format!("SELECT o FROM t WHERE {}o", "NOT ".repeat(n))
    });
    out.push(("NOT nested", n, text));
    let (n, text) = tallest(200, |n| format!("SELECT {}i FROM t", "- ".repeat(n)));
    out.push(("unary `-` nested", n, text));
    let (n, text) = tallest(200, |n| {
        format!(
            "SELECT {}i{} FROM t",
            "CAST(".repeat(n),
            " AS INTEGER)".repeat(n)
        )
    });
    out.push(("CAST nested", n, text));
    let (n, text) = tallest(200, |n| {
        format!("SELECT o FROM t WHERE o{}", " = o".repeat(n))
    });
    out.push(("a chain of `=`", n, text));
    let (n, text) = tallest(200, |n| {
        format!("SELECT o FROM t WHERE o{}", " IN (o)".repeat(n))
    });
    out.push(("a chain of IN", n, text));
    // Each list searched (`docs/sql-in-list-plan.md`).
    let (n, text) = tallest(200, |n| {
        format!(
            "SELECT o FROM t WHERE o{}",
            " IN (TRUE, FALSE, TRUE, FALSE)".repeat(n)
        )
    });
    out.push(("a chain of IN, each list searched", n, text));
    let (n, text) = tallest(200, |n| format!("SELECT o{} FROM t", " IS NULL".repeat(n)));
    out.push(("a chain of IS NULL", n, text));
    let (n, text) = tallest(200, |n| format!("SELECT o{} FROM t", " IS TRUE".repeat(n)));
    out.push(("a chain of IS TRUE", n, text));
    let (n, text) = tallest(200, |n| {
        format!("SELECT s{} FROM t", " COLLATE nocase".repeat(n))
    });
    out.push(("a chain of COLLATE", n, text));
    let (n, text) = tallest(200, |n| {
        format!("SELECT i FROM t WHERE o{}", " AND o".repeat(n))
    });
    // A flat list: as long as asked for, one level tall.
    out.push(("a chain of AND", n, text));
    out.extend(calls());
    out.extend(tails());
    out.extend(aggregates());
    out.extend(writes());
    out.extend(joins());
    out.extend(subqueries());
    out.extend(rows());
    out.extend(unions());
    out.extend(conditions());
    out.extend(proofs());
    out.extend(merges());
    out.extend(from_rows());
    out
}

/// The shapes of `docs/sql-from-rows-plan.md`, section 4, whose subqueries in `FROM` lie on the
/// stack while the query around them runs, up to `subquery::OPEN` of them: `LIMIT`s nested as
/// deep as the parser takes, alone and each joined to a table; `UNION ALL`s and `DISTINCT`s;
/// `LIMIT`s with the deepest correlated subqueries in the outermost item; and scalar subqueries
/// nested, each over three `LIMIT`s of its own. The deepest reads one row of `c`.
fn from_rows() -> Vec<(&'static str, usize, String)> {
    let nested = |n: usize, inner: &str, around: &dyn Fn(&str) -> String| {
        (0..n).fold(inner.to_string(), |q, _| around(&q))
    };
    let limit = "SELECT id, i FROM c WHERE id = 0 LIMIT 9";
    let limits = |q: &str| format!("SELECT id, i FROM ({q}) d LIMIT 9");
    let mut out = Vec::new();
    let (n, text) = tallest(20, |n| nested(n, limit, &limits));
    out.push(("LIMITs in FROM nested", n, text));
    let (n, text) = tallest(20, |n| {
        nested(n, limit, &|q| {
            format!("SELECT d.id, d.i FROM ({q}) d CROSS JOIN c WHERE c.id = d.id LIMIT 9")
        })
    });
    out.push(("LIMITs in FROM nested, each joined", n, text));
    let (n, text) = tallest(20, |n| {
        let arms = |q: &str| format!("SELECT id, i FROM ({q}) d UNION ALL SELECT id, i FROM c");
        format!("{} LIMIT 1", nested(n, "SELECT id, i FROM c", &arms))
    });
    out.push(("UNION ALLs in FROM nested, a LIMIT around", n, text));
    let (n, text) = tallest(20, |n| {
        nested(n, "SELECT DISTINCT i, j FROM c WHERE id = 0", &|q| {
            format!("SELECT DISTINCT i, i + j AS j FROM ({q}) d")
        })
    });
    out.push(("DISTINCTs in FROM nested", n, text));
    // `n` scalar subqueries, each correlated with the one around it, the first with `d`.
    let correlated = |n: usize| {
        (0..n).rev().fold(String::new(), |q, l| {
            let around = match l {
                0 => "d".to_string(),
                l => format!("c{}", l - 1),
            };
            let inner = match q.is_empty() {
                true => String::new(),
                false => format!(" AND {q} IS NOT NULL"),
            };
            format!(
                "(SELECT c{l}.id FROM c c{l} WHERE c{l}.i = {around}.i AND c{l}.id < 1 \
                 AND c{l}.id >= 0{inner})"
            )
        })
    };
    let (deep, _) = tallest(20, |n| format!("SELECT {} FROM c d", correlated(n)));
    let (n, text) = tallest(20, |n| {
        let from = nested(n, limit, &limits);
        format!("SELECT {} FROM ({from}) d", correlated(deep))
    });
    out.push(("LIMITs in FROM nested, correlated items around", n, text));
    let (n, text) = tallest(20, |n| {
        let q = nested(n, "0", &|q| {
            format!(
                "(SELECT max(d.i) + max({q}) FROM (SELECT i FROM (SELECT i FROM (SELECT i FROM c \
                 LIMIT 9) x LIMIT 8) y LIMIT 7) d)"
            )
        });
        format!("SELECT {q} FROM k")
    });
    out.push(("scalar subqueries nested, each over three LIMITs", n, text));
    out
}

/// The merges (`docs/sql-from-merge-plan.md`, section 14): subqueries in `FROM` nested,
/// each with a `WHERE`, merged to one block a round at a time; the same, each item `+ 1`
/// of the one below; the tallest item named once at the top of a `WHERE`, which merges,
/// and named inside the tallest chain, which does not; an item naming the column below
/// twice, nested, which the budget stops; a join of 16 subqueries of one table each; a
/// condition carried through groupings nested, and into a compound of 2,000 arms; and a
/// `LEFT`-joined subquery merged whose `WHERE` is the tallest chain. Each gives one row at
/// most: `u` has one, and the compound's condition keeps none.
fn merges() -> Vec<(&'static str, usize, String)> {
    let mut out = Vec::new();
    let (n, text) = tallest(20, |n| {
        format!(
            "SELECT * FROM {}u{} w",
            "(SELECT * FROM ".repeat(n),
            " w WHERE w.i = 0)".repeat(n)
        )
    });
    out.push((
        "subqueries in FROM nested, each with a WHERE, merged",
        n,
        text,
    ));
    let (n, text) = tallest(20, |n| {
        format!(
            "SELECT * FROM {}u{} w",
            "(SELECT w.i + 1 AS i FROM ".repeat(n),
            " w)".repeat(n)
        )
    });
    out.push((
        "subqueries in FROM nested, each item `+ 1` of the one below",
        n,
        text,
    ));
    let (n, text) = tallest(200, |n| {
        format!(
            "SELECT w.v FROM (SELECT i{} AS v FROM u) w WHERE w.v = 0",
            " + i".repeat(n)
        )
    });
    out.push((
        "the tallest item named at the top of a WHERE, merged",
        n,
        text,
    ));
    let (n, text) = tallest(200, |n| {
        format!(
            "SELECT w.v FROM (SELECT i{} AS v FROM u) w WHERE w.v{} = 0",
            " + i".repeat(n),
            " + w.v".repeat(n)
        )
    });
    out.push((
        "the tallest item named inside the tallest chain, left",
        n,
        text,
    ));
    let (n, text) = tallest(20, |n| {
        format!(
            "SELECT * FROM {}u{} w",
            "(SELECT w.i + w.i AS i FROM ".repeat(n),
            " w)".repeat(n)
        )
    });
    out.push((
        "subqueries in FROM nested, each naming the one below twice",
        n,
        text,
    ));
    let sources: Vec<String> = (0..16)
        .map(|k| match k {
            0 => "(SELECT * FROM u) w0".to_string(),
            k => format!("JOIN (SELECT * FROM u) w{k} ON w{k}.i = w{}.i", k - 1),
        })
        .collect();
    let text = format!("SELECT w0.i FROM {}", sources.join(" "));
    out.push(("a join of 16 subqueries in FROM, merged", 16, text));
    let (n, text) = tallest(20, |n| {
        format!(
            "SELECT * FROM {}u{} WHERE w.i = 0",
            "(SELECT i FROM ".repeat(n),
            " GROUP BY i) w".repeat(n)
        )
    });
    out.push(("a condition carried through groupings nested", n, text));
    let arms: Vec<String> = (0..2_000).map(|_| "SELECT i FROM u".to_string()).collect();
    let text = format!(
        "SELECT * FROM ({}) w WHERE w.i = 1",
        arms.join(" UNION ALL ")
    );
    out.push((
        "a condition carried into a compound of 2,000 arms",
        2_000,
        text,
    ));
    let (n, text) = tallest(200, |n| {
        format!(
            "SELECT k.id FROM k LEFT JOIN (SELECT * FROM u WHERE u.i{} = 0) w ON w.i = k.i",
            " + u.i".repeat(n)
        )
    });
    out.push((
        "a LEFT-joined subquery merged, its WHERE the tallest chain",
        n,
        text,
    ));
    out
}

/// A block's conditions rewritten (`docs/sql-conditions-plan.md`, section 13): an `OR` of
/// 200 points of one column, made an `IN`; an `OR` of two arms whose common factor is the
/// tallest chain of `+` compared with a constant, so that `same` walks it and it is taken
/// out; an `OR` of two arms of the tallest chains with no factor, which the rule reads and
/// leaves as it is, alone and innermost of the deepest `EXISTS` (with chains of 100);
/// 127 equalities of two columns of two tables, a class, beside a condition copied
/// through it; and a `HAVING` on a key of
/// the tallest kinds, a constant folded from the tallest chain, which moves, and the
/// tallest chain over the key, which does not.
fn conditions() -> Vec<(&'static str, usize, String)> {
    let mut out = Vec::new();
    let (n, text) = tallest(200, |n| {
        let arms: Vec<String> = (0..n).map(|k| format!("i = {}", -1 - k as i64)).collect();
        format!("SELECT i FROM t WHERE {}", arms.join(" OR "))
    });
    out.push(("an OR of points of one column", n, text));
    let (n, text) = tallest(200, |n| {
        let chain = format!("i{} = 1", " + i".repeat(n));
        format!("SELECT i FROM t WHERE ({chain} AND o) OR ({chain} AND NOT o)")
    });
    out.push(("an OR whose factor is a chain of `+`", n, text));
    let (n, text) = tallest(200, |n| {
        let chain = format!("i{}", " + i".repeat(n));
        format!("SELECT i FROM t WHERE ({chain} = 1 AND o) OR ({chain} = 2 AND NOT o)")
    });
    out.push(("an OR of two arms of chains of `+`, no factor", n, text));
    let (n, text) = tallest(20, |n| {
        let chain = format!("i{}", " + i".repeat(100));
        let open = "EXISTS (SELECT 1 FROM u WHERE ".repeat(n);
        format!(
            "SELECT i FROM u v WHERE {open}({chain} = 1 AND o) OR ({chain} = 2 AND NOT o){}",
            ")".repeat(n)
        )
    });
    out.push(("EXISTS nested, over an OR of two chains of `+`", n, text));
    let (n, text) = tallest(127, |n| {
        let all: Vec<&str> = (0..n).map(|_| "t.i = u.i").collect();
        format!(
            "SELECT t.i FROM t, u WHERE {} AND t.i = 1",
            all.join(" AND ")
        )
    });
    out.push(("a chain of equalities of two columns", n, text));
    let (n, text) = tallest(200, |n| {
        format!(
            "SELECT count(*) FROM t GROUP BY i HAVING i = 1{}",
            " + 1".repeat(n)
        )
    });
    out.push(("a HAVING on a key: a constant of a chain of `+`", n, text));
    let (n, text) = tallest(200, |n| {
        format!(
            "SELECT count(*) FROM t GROUP BY i HAVING i{} = 0",
            " + i".repeat(n)
        )
    });
    out.push(("a HAVING on a key: a chain of `+` over the key", n, text));
    out
}

/// The proofs (`docs/sql-proofs-plan.md`, section 18), on `t`, `u` and `k`, `t` again with
/// `id` its key: 127 aggregates the same in a chain, merged; an alias of the tallest item
/// as a `DISTINCT`'s item and as a sort key, both proved away; two of the tallest
/// uncorrelated subqueries the same, alone and innermost of 16 `EXISTS`, given one number;
/// an `EXISTS` of a `DISTINCT` and of a plain `UNION`, nested 16 deep, left out; a `LEFT`
/// join dropped whose `ON` is the tallest chain; one made inner under the tallest `WHERE`,
/// which can fail and waits; and a `UNION` of 2,000 arms each of another constant, made a
/// `UNION ALL`.
fn proofs() -> Vec<(&'static str, usize, String)> {
    let mut out = Vec::new();
    let (n, text) = tallest(200, |n| {
        format!("SELECT count(*){} FROM t", " + count(*)".repeat(n))
    });
    out.push(("a chain of the same aggregate", n, text));
    let (n, text) = tallest(200, |n| {
        format!(
            "SELECT DISTINCT i{} AS a, id FROM k WHERE id = 0 ORDER BY a",
            " + i".repeat(n)
        )
    });
    out.push((
        "an alias of a chain of `+` as a DISTINCT's item and a sort key that go",
        n,
        text,
    ));
    let (n, text) = tallest(200, |n| {
        let chain = format!("i{}", " + i".repeat(n));
        format!(
            "SELECT i FROM u v WHERE v.i <= (SELECT {chain} FROM u) AND v.i >= (SELECT {chain} FROM u)"
        )
    });
    out.push(("two subqueries the same of a chain of `+`", n, text));
    let (n, text) = tallest(20, |n| {
        let chain = format!("i{}", " + i".repeat(100));
        let open = "EXISTS (SELECT 1 FROM u WHERE ".repeat(n);
        format!(
            "SELECT i FROM u v WHERE {open}(SELECT {chain} FROM u) = (SELECT {chain} FROM u){}",
            ")".repeat(n)
        )
    });
    out.push(("EXISTS nested, over two subqueries the same", n, text));
    let (n, text) = tallest(20, |n| {
        let open = "EXISTS (SELECT DISTINCT i FROM u WHERE ".repeat(n);
        let close = " UNION SELECT i FROM t)".repeat(n);
        format!("SELECT i FROM u v WHERE {open}o{close}")
    });
    out.push(("EXISTS nested, of a DISTINCT and a plain UNION", n, text));
    let (n, text) = tallest(200, |n| {
        format!(
            "SELECT u.i FROM u LEFT JOIN k ON k.id = u.i AND u.o{}",
            " BETWEEN u.o AND u.o".repeat(n)
        )
    });
    out.push(("a LEFT join dropped, its ON a chain of BETWEEN", n, text));
    let (n, text) = tallest(200, |n| {
        format!(
            "SELECT u.i FROM u LEFT JOIN k ON k.i = u.i WHERE k.i{} = 0",
            " + k.i".repeat(n)
        )
    });
    out.push(("a LEFT join made inner, its WHERE a chain of `+`", n, text));
    // Each level's pass reads the facts of the level under it (`known::of`), drops its
    // `LEFT` join and keeps its `DISTINCT` and its sort, which the level above reads.
    let (n, text) = tallest(20, |n| {
        format!(
            "SELECT * FROM {}u{} w",
            "(SELECT DISTINCT w.i, w.o FROM ".repeat(n),
            " w LEFT JOIN k ON k.id = w.i ORDER BY w.i)".repeat(n)
        )
    });
    out.push((
        "subqueries in FROM nested, each sorted, a DISTINCT and a LEFT join",
        n,
        text,
    ));
    let arms: Vec<String> = (0..2_000)
        .map(|k| format!("SELECT {k}, id FROM k"))
        .collect();
    let text = format!("{} LIMIT 1", arms.join(" UNION "));
    out.push(("a UNION of 2,000 arms of constants", 2_000, text));
    out
}

/// Compounds (`docs/sql-union-plan.md`, section 8): a compound as each of the subqueries
/// nested as deep as the parser takes them, a scalar's, one in `FROM`, one after an `IN`
/// naming the statement's column, and one as the sort key of the compound around it; the tallest expression as a second arm's item,
/// in a second arm's `WHERE` and as the compound's sort key, and an alias of it named in
/// the compound's sort key's chain; and a chain of 2,000 arms. Each on `u`, which no
/// write of the test changes, and of one row: its arms' rows are equal, or the second
/// arm's none.
fn unions() -> Vec<(&'static str, usize, String)> {
    let mut out = Vec::new();
    let (n, text) = tallest(20, |n| {
        format!(
            "SELECT {}v.i{} FROM u v",
            "(SELECT ".repeat(n),
            " + v.i FROM u UNION SELECT i FROM u WHERE FALSE)".repeat(n)
        )
    });
    out.push((
        "compounds as scalar subqueries nested, each naming the statement's column",
        n,
        text,
    ));
    let (n, text) = tallest(20, |n| {
        format!(
            "SELECT * FROM {}u{}",
            "(SELECT * FROM ".repeat(n),
            " UNION SELECT * FROM u) w".repeat(n)
        )
    });
    out.push(("compounds in FROM nested", n, text));
    let (n, text) = tallest(20, |n| {
        let open = "v.i IN (SELECT i FROM u WHERE ".repeat(n);
        let close = " UNION SELECT i FROM u)".repeat(n);
        format!("SELECT i FROM u v WHERE {open}TRUE{close}")
    });
    out.push((
        "compounds after IN nested, each naming the statement's column",
        n,
        text,
    ));
    // Through the sort key: each compound's key a scalar subquery that is the next.
    let (n, text) = tallest(20, |n| {
        let open = "(SELECT i FROM u UNION SELECT i FROM u ORDER BY ".repeat(n);
        format!(
            "SELECT i FROM u UNION SELECT i FROM u ORDER BY {open}i{}",
            ")".repeat(n)
        )
    });
    out.push(("compounds nested through the sort key", n, text));
    let (n, text) = tallest(200, |n| {
        format!("SELECT i FROM u UNION SELECT i{} FROM u", " + i".repeat(n))
    });
    out.push(("a second arm's item: a chain of `+`", n, text));
    let (n, text) = tallest(200, |n| {
        format!(
            "SELECT i FROM u UNION SELECT i FROM u WHERE i{} = i",
            " + i".repeat(n)
        )
    });
    out.push(("a second arm's WHERE: a chain of `+`", n, text));
    let (n, text) = tallest(200, |n| {
        format!(
            "SELECT i FROM u UNION SELECT i FROM u ORDER BY i{}",
            " + i".repeat(n)
        )
    });
    out.push(("a compound's sort key: a chain of `+`", n, text));
    let (n, text) = tallest(200, |n| {
        let chain = " + i".repeat(n);
        let named = " + q".repeat(n);
        format!("SELECT i{chain} AS q FROM u UNION SELECT i FROM u ORDER BY q{named}")
    });
    out.push((
        "an alias of a chain of `+` in a compound's sort key's chain",
        n,
        text,
    ));
    let text = format!("SELECT i FROM u{}", " UNION SELECT i FROM u".repeat(1_999));
    out.push(("a chain of 2,000 arms", 2_000, text));
    out
}

/// Row values (`docs/sql-row-values-plan.md`, section 10): a comparison, a `BETWEEN` and
/// an `IN` of rows of the tallest elements; rows nested through a comparison in an
/// element; a row `BETWEEN` nested through its operand; `IN`, `ALL` and row subqueries nested as deep as the parser takes them,
/// uncorrelated and each naming the statement's column; and the writes: an assignment to
/// several columns of the tallest values and of nested row subqueries, a `DELETE` of
/// nested `IN`s of rows. On `u`, which no write of the test changes, of one row, where a
/// subquery reads it.
fn rows() -> Vec<(&'static str, usize, String)> {
    let mut out = Vec::new();
    let (n, text) = tallest(200, |n| {
        format!("SELECT i FROM t WHERE (i{}, o) = (i, o)", " + i".repeat(n))
    });
    out.push(("a row `=` of the tallest element", n, text));
    let (n, text) = tallest(200, |n| {
        format!("SELECT i FROM t WHERE (o, i{}) < (o, i)", " + i".repeat(n))
    });
    out.push(("a row `<` of the tallest element", n, text));
    let (n, text) = tallest(200, |n| {
        format!(
            "SELECT i FROM t WHERE (i{}, o) BETWEEN (i, o) AND (i, o)",
            " + i".repeat(n)
        )
    });
    out.push(("a row BETWEEN of the tallest element", n, text));
    let (n, text) = tallest(200, |n| {
        format!(
            "SELECT i FROM t WHERE (o, i{}) IN ((o, i), (TRUE, 0))",
            " + i".repeat(n)
        )
    });
    out.push(("a row IN of the tallest element", n, text));
    let (n, text) = tallest(200, |n| {
        let mut e = "o".to_string();
        for _ in 0..n {
            e = format!("(({e}, o) = (o, o))");
        }
        format!("SELECT i FROM t WHERE {e}")
    });
    out.push(("rows nested through a comparison in an element", n, text));
    let (n, text) = tallest(200, |n| {
        let mut e = "(i, i) BETWEEN (1, 2) AND (3, 4)".to_string();
        for _ in 0..n {
            e = format!("(({e}), i) BETWEEN (FALSE, 1) AND (TRUE, 4)");
        }
        format!("SELECT i FROM t WHERE {e}")
    });
    out.push(("a row BETWEEN nested through its operand", n, text));
    let (n, text) = tallest(20, |n| {
        let open = "(i, o) IN (SELECT i, o FROM u WHERE ".repeat(n);
        format!("SELECT i FROM u v WHERE {open}TRUE{}", ")".repeat(n))
    });
    out.push(("IN of rows nested, uncorrelated", n, text));
    let (n, text) = tallest(20, |n| {
        let open = "(v.i, o) IN (SELECT i, o FROM u WHERE ".repeat(n);
        format!("SELECT i FROM u v WHERE {open}TRUE{}", ")".repeat(n))
    });
    out.push((
        "IN of rows nested, each naming the statement's column",
        n,
        text,
    ));
    let (n, text) = tallest(20, |n| {
        let open = "(v.i, v.o) >= ALL (SELECT i, o FROM u WHERE ".repeat(n);
        format!("SELECT i FROM u v WHERE {open}TRUE{}", ")".repeat(n))
    });
    out.push((
        "ALL of rows nested, each naming the statement's column",
        n,
        text,
    ));
    let (n, text) = tallest(20, |n| {
        let open = "(v.i, v.o) = (SELECT i, o FROM u WHERE ".repeat(n);
        format!("SELECT i FROM u v WHERE {open}TRUE{}", ")".repeat(n))
    });
    out.push((
        "row subqueries nested, each naming the statement's column",
        n,
        text,
    ));
    let (n, text) = tallest(20, |n| {
        let open = "(i, o) < (SELECT i, o FROM u WHERE ".repeat(n);
        format!("SELECT {open}TRUE{} FROM u", ")".repeat(n))
    });
    out.push(("row subqueries nested as a select item", n, text));
    // Writes.
    let (n, text) = tallest(200, |n| {
        let chain = " + i".repeat(n);
        format!("UPDATE t SET (i, o) = (i{chain}, o)")
    });
    out.push(("an UPDATE: several columns of the tallest values", n, text));
    let (n, text) = tallest(20, |n| {
        let open = "(SELECT t.i, o FROM u WHERE (i, o) = ".repeat(n);
        format!("UPDATE t SET (i, o) = {open}(i, o){}", ")".repeat(n))
    });
    out.push(("an UPDATE: row subqueries nested in a SET", n, text));
    let (n, text) = tallest(20, |n| {
        let open = "(t.i, o) IN (SELECT i, o FROM u WHERE ".repeat(n);
        format!("DELETE FROM t WHERE {open}FALSE{}", ")".repeat(n))
    });
    out.push((
        "a DELETE: IN of rows nested, each naming the target",
        n,
        text,
    ));
    out
}

/// Subqueries (`docs/sql-subqueries-plan.md`, section 14): nested as deep as the parser
/// takes, each naming a column of the statement's query, so that each captures it; on
/// `u`, which no write of the test changes, of one row.
fn subqueries() -> Vec<(&'static str, usize, String)> {
    let mut out = Vec::new();
    let (n, text) = tallest(20, |n| {
        format!(
            "SELECT {}v.i{} FROM u v",
            "(SELECT ".repeat(n),
            " + v.i FROM u)".repeat(n)
        )
    });
    out.push((
        "scalar subqueries nested, each naming the statement's column",
        n,
        text,
    ));
    let (n, text) = tallest(20, |n| {
        format!(
            "SELECT {}i{} FROM u",
            "(SELECT ".repeat(n),
            " + i FROM u)".repeat(n)
        )
    });
    out.push(("scalar subqueries nested, uncorrelated", n, text));
    let (n, text) = tallest(20, |n| {
        let open = "EXISTS (SELECT 1 FROM u WHERE ".repeat(n);
        format!("SELECT i FROM u v WHERE {open}o{}", ")".repeat(n))
    });
    out.push(("EXISTS nested, uncorrelated", n, text));
    let (n, text) = tallest(20, |n| {
        let open = "EXISTS (SELECT 1 FROM u WHERE ".repeat(n);
        format!("SELECT i FROM u v WHERE {open}v.o{}", ")".repeat(n))
    });
    out.push(("EXISTS nested, each naming the statement's column", n, text));
    let (n, text) = tallest(20, |n| {
        let open = "i IN (SELECT i FROM u WHERE ".repeat(n);
        format!("SELECT i FROM u v WHERE {open}TRUE{}", ")".repeat(n))
    });
    out.push(("IN nested, uncorrelated", n, text));
    let (n, text) = tallest(20, |n| {
        let open = "v.i IN (SELECT i FROM u WHERE ".repeat(n);
        format!("SELECT i FROM u v WHERE {open}TRUE{}", ")".repeat(n))
    });
    out.push(("IN nested, each naming the statement's column", n, text));
    // Quantified comparisons (`docs/sql-quantified-plan.md`, section 13).
    let (n, text) = tallest(20, |n| {
        let open = "i < ANY (SELECT i FROM u WHERE ".repeat(n);
        format!("SELECT i FROM u v WHERE {open}TRUE{}", ")".repeat(n))
    });
    out.push(("ANY nested, uncorrelated", n, text));
    let (n, text) = tallest(20, |n| {
        let open = "v.i >= ALL (SELECT i FROM u WHERE ".repeat(n);
        format!("SELECT i FROM u v WHERE {open}TRUE{}", ")".repeat(n))
    });
    out.push(("ALL nested, each naming the statement's column", n, text));
    let (n, text) = tallest(20, |n| {
        let open = "v.i <> ANY (SELECT i FROM u WHERE ".repeat(n);
        format!("SELECT {open}TRUE{} FROM u v", ")".repeat(n))
    });
    out.push((
        "ANY nested as a select item, each naming its column",
        n,
        text,
    ));
    let (n, text) = tallest(200, |n| {
        format!(
            "SELECT i FROM u WHERE i{} > ALL (SELECT i FROM u)",
            " + i".repeat(n)
        )
    });
    out.push(("an ALL's operand: a chain of `+`", n, text));
    // A chain of them through the operand, BOOLEAN at each level, and the same as an
    // alias copied into a `WHERE`'s chain: a bound tree of some 250 levels.
    let (n, text) = tallest(200, |n| {
        format!(
            "SELECT i FROM u WHERE o{}",
            " >= ANY (SELECT o FROM u)".repeat(n)
        )
    });
    out.push(("a chain of ANY", n, text));
    let (n, text) = tallest(200, |n| {
        let chain = " <= ALL (SELECT o FROM u)".repeat(n);
        format!("SELECT o{chain} AS q FROM u WHERE q{chain}")
    });
    out.push(("an alias of a chain of ALL in a WHERE's chain", n, text));
    let (n, text) = tallest(20, |n| {
        format!(
            "SELECT * FROM {}u{}",
            "(SELECT * FROM ".repeat(n),
            ") w".repeat(n)
        )
    });
    out.push(("subqueries in FROM nested", n, text));
    // The tallest expression inside four subqueries, and as the operand of an `IN`.
    let (n, text) = tallest(200, |n| {
        format!(
            "SELECT (SELECT (SELECT (SELECT i{} FROM u) FROM u) FROM u) FROM u v",
            " + v.i".repeat(n)
        )
    });
    out.push(("a chain of `+` inside four subqueries", n, text));
    let (n, text) = tallest(200, |n| {
        format!(
            "SELECT i FROM u WHERE i{} IN (SELECT i FROM u)",
            " + i".repeat(n)
        )
    });
    out.push(("an IN's operand: a chain of `+`", n, text));
    // An alias of the tallest item named in the tallest `WHERE` and `ON`: the item's bound
    // value copied in, a tree about twice as tall as the parser lets an expression be.
    let (n, text) = tallest(200, |n| {
        format!(
            "SELECT i{} AS k FROM u WHERE k{} = 0",
            " + i".repeat(n),
            " + i".repeat(n)
        )
    });
    out.push(("an alias of a chain of `+` in a WHERE's chain", n, text));
    let (n, text) = tallest(200, |n| {
        format!(
            "SELECT v.i{} AS k FROM u v JOIN u ON k{} = u.i",
            " + v.i".repeat(n),
            " + u.i".repeat(n)
        )
    });
    out.push(("an alias of a chain of `+` in an ON's chain", n, text));
    // Writes.
    let (n, text) = tallest(20, |n| {
        format!(
            "UPDATE t SET i = {}i{}",
            "(SELECT ".repeat(n),
            " + t.i * 0 FROM u)".repeat(n)
        )
    });
    out.push((
        "an UPDATE: scalar subqueries nested, each naming the target",
        n,
        text,
    ));
    let (n, text) = tallest(20, |n| {
        let open = "EXISTS (SELECT 1 FROM u WHERE ".repeat(n);
        format!("DELETE FROM t WHERE {open}FALSE{}", ")".repeat(n))
    });
    out.push(("a DELETE: EXISTS nested", n, text));
    let (n, text) = tallest(20, |n| {
        let open = "t.i > ALL (SELECT i FROM u WHERE ".repeat(n);
        format!("UPDATE t SET i = 0 WHERE {open}TRUE{}", ")".repeat(n))
    });
    out.push(("an UPDATE: ALL nested, each naming the target", n, text));
    let (n, text) = tallest(20, |n| {
        let open = "t.i < ANY (SELECT i FROM u WHERE ".repeat(n);
        format!("DELETE FROM t WHERE {open}FALSE{}", ")".repeat(n))
    });
    out.push(("a DELETE: ANY nested, each naming the target", n, text));
    out
}

/// Joins (`docs/sql-joins-plan.md`, section 17): the tallest expressions as an `ON` and
/// as a `WHERE` over two tables, `t` and `u`, of one row each.
fn joins() -> Vec<(&'static str, usize, String)> {
    let mut out = Vec::new();
    let (n, text) = tallest(200, |n| {
        format!(
            "SELECT count(*) FROM t JOIN u ON u.o{}",
            " BETWEEN t.o AND u.o".repeat(n)
        )
    });
    out.push(("an ON: a chain of BETWEEN", n, text));
    let (n, text) = tallest(200, |n| {
        format!("SELECT count(*) FROM t JOIN u ON {}u.o", "NOT ".repeat(n))
    });
    out.push(("an ON: NOT nested", n, text));
    let (n, text) = tallest(200, |n| {
        format!(
            "SELECT count(*) FROM t JOIN u ON u.i = t.i{}",
            " + u.i".repeat(n)
        )
    });
    out.push(("an ON: a chain of `+`", n, text));
    let (n, text) = tallest(200, |n| {
        format!(
            "SELECT count(*) FROM t LEFT JOIN u ON u.i = {}t.i",
            "- ".repeat(n)
        )
    });
    out.push(("a LEFT JOIN's ON: unary `-` nested", n, text));
    let (n, text) = tallest(200, |n| {
        format!("SELECT count(*) FROM t, u WHERE t.o{}", " = u.o".repeat(n))
    });
    out.push(("a WHERE over two tables: a chain of `=`", n, text));
    let (n, text) = tallest(200, |n| {
        format!(
            "SELECT count(*) FROM t, u WHERE t.o{}",
            " BETWEEN u.o AND t.o".repeat(n)
        )
    });
    out.push(("a WHERE over two tables: a chain of BETWEEN", n, text));
    let (n, text) = tallest(200, |n| {
        format!(
            "SELECT count(*) FROM t RIGHT JOIN u ON TRUE WHERE t.i{} = 0",
            " + u.i".repeat(n)
        )
    });
    out.push(("a WHERE waiting for a group: a chain of `+`", n, text));
    out
}

/// Aggregates (`docs/sql-aggregates-plan.md`, section 17): the tallest expressions as
/// an aggregate's argument, a chain of aggregates, the tallest as a key of a `GROUP
/// BY` and as a `HAVING`, and an alias of the tallest item named in a key and in a
/// `HAVING`, each also under `DISTINCT`.
fn aggregates() -> Vec<(&'static str, usize, String)> {
    let mut out = Vec::new();
    let mut both = |what: &'static str, n: usize, text: String| {
        let distinct = text.replacen("SELECT ", "SELECT DISTINCT ", 1);
        out.push((what, n, text));
        out.push((what, n, distinct));
    };
    let (n, text) = tallest(200, |n| format!("SELECT sum(i{}) FROM t", " + i".repeat(n)));
    both("an aggregate's argument: a chain of `+`", n, text);
    let (n, text) = tallest(200, |n| {
        format!("SELECT count(o{}) FROM t", " BETWEEN o AND o".repeat(n))
    });
    both("an aggregate's argument: a chain of BETWEEN", n, text);
    let (n, text) = tallest(200, |n| format!("SELECT max({}i) FROM t", "- ".repeat(n)));
    both("an aggregate's argument: unary `-` nested", n, text);
    let (n, text) = tallest(200, |n| {
        format!("SELECT count(*){} FROM t", " + count(*)".repeat(n))
    });
    both("a chain of `+` of aggregates", n, text);
    let (n, text) = tallest(200, |n| {
        format!("SELECT count(*) FROM t GROUP BY i{}", " + i".repeat(n))
    });
    both("a key: a chain of `+`", n, text);
    let (n, text) = tallest(200, |n| {
        format!(
            "SELECT count(*) FROM t GROUP BY o{}",
            " BETWEEN o AND o".repeat(n)
        )
    });
    both("a key: a chain of BETWEEN", n, text);
    let (n, text) = tallest(200, |n| {
        format!(
            "SELECT count(*) FROM t GROUP BY i HAVING o{}",
            " BETWEEN o AND o".repeat(n)
        )
    });
    both("a HAVING: a chain of BETWEEN", n, text);
    let (n, text) = tallest(200, |n| {
        format!(
            "SELECT count(*) FROM t GROUP BY i HAVING {}count(*) > 0",
            "NOT ".repeat(n)
        )
    });
    both("a HAVING: NOT nested", n, text);
    let (n, text) = tallest(200, |n| {
        format!(
            "SELECT i{} AS x, count(*) FROM t GROUP BY x HAVING x IS NOT NULL ORDER BY -x",
            " + i".repeat(n)
        )
    });
    both(
        "an alias of a chain of `+` in a key, a HAVING and a sort key",
        n,
        text,
    );
    // An alias named inside a tall expression: its item's bound value is copied in, so
    // the bound tree is about twice as tall as the parser lets an expression be.
    let (n, text) = tallest(200, |n| {
        let chain = " + i".repeat(n);
        format!("SELECT i{chain} AS x FROM t ORDER BY x{chain}")
    });
    both("an alias inside a sort key's chain of `+`", n, text);
    let (n, text) = tallest(200, |n| {
        let chain = " + i".repeat(n);
        format!(
            "SELECT i{chain} AS x, count(*) FROM t GROUP BY x{chain} \
             HAVING sum(x{chain}) IS NOT NULL"
        )
    });
    both("an alias inside the chains of a key and a HAVING", n, text);
    out
}

/// Calls and `LIKE`: calls nested, alone, as a call's argument and as each operand of a
/// `LIKE`; the tallest TEXT expressions as a `LIKE`'s value, pattern and escape.
fn calls() -> Vec<(&'static str, usize, String)> {
    let mut out = Vec::new();
    let nested = |f: &str, inner: &str, n: usize| {
        format!("{}{inner}{}", format!("{f}(").repeat(n), ")".repeat(n))
    };
    let (n, text) = tallest(200, |n| format!("SELECT {} FROM t", nested("abs", "i", n)));
    out.push(("calls nested", n, text));
    let (n, text) = tallest(200, |n| {
        format!("SELECT coalesce(s, {}) FROM t", nested("lower", "s", n))
    });
    out.push(("calls nested as a call's argument", n, text));
    let (n, text) = tallest(200, |n| format!("SELECT abs(i{}) FROM t", " + i".repeat(n)));
    out.push(("a call's argument: a chain of `+`", n, text));
    let (n, text) = tallest(200, |n| {
        format!(
            "SELECT o FROM t WHERE {} LIKE 'a%'",
            nested("upper", "s", n)
        )
    });
    out.push(("calls nested as a LIKE's value", n, text));
    let (n, text) = tallest(200, |n| {
        format!("SELECT o FROM t WHERE s LIKE {}", nested("lower", "s", n))
    });
    out.push(("calls nested as a LIKE's pattern", n, text));
    let (n, text) = tallest(200, |n| {
        format!(
            "SELECT o FROM t WHERE s LIKE 'a%' ESCAPE {}",
            nested("trim", "'!'", n)
        )
    });
    out.push(("calls nested as a LIKE's escape", n, text));
    let (n, text) = tallest(200, |n| {
        format!(
            "SELECT o FROM t WHERE s{} LIKE 'a%'",
            " COLLATE nocase".repeat(n)
        )
    });
    out.push(("a LIKE's value: a chain of COLLATE", n, text));
    let (n, text) = tallest(200, |n| {
        format!(
            "SELECT o FROM t WHERE s LIKE 'a%'{}",
            " COLLATE binary".repeat(n)
        )
    });
    out.push(("a LIKE's pattern: a chain of COLLATE", n, text));
    let (n, text) = tallest(200, |n| {
        format!(
            "SELECT o FROM t WHERE s LIKE 'a%' ESCAPE '!'{}",
            " COLLATE nocase".repeat(n)
        )
    });
    out.push(("a LIKE's escape: a chain of COLLATE", n, text));
    let (n, text) = tallest(200, |n| {
        format!(
            "SELECT o FROM t WHERE s LIKE {}s{}",
            "CAST(".repeat(n),
            " AS TEXT)".repeat(n)
        )
    });
    out.push(("a LIKE's pattern: CAST nested", n, text));
    // A `LIKE` inside a `LIKE`, through a cast of its BOOLEAN to TEXT: as the value,
    // and as a pattern read for each row, a `Bound` inside a `Pattern` each level.
    let (n, text) = tallest(200, |n| {
        format!(
            "SELECT o FROM t WHERE {}s{}",
            "CAST(".repeat(n),
            " LIKE 'a' AS TEXT)".repeat(n)
        ) + " LIKE 'a'"
    });
    out.push(("LIKE nested as a LIKE's value", n, text));
    let (n, text) = tallest(200, |n| {
        format!(
            "SELECT o FROM t WHERE {}s{}",
            "s LIKE CAST(".repeat(n),
            " AS TEXT)".repeat(n)
        )
    });
    out.push(("LIKE nested as a LIKE's pattern", n, text));
    out
}

/// The tallest expressions in a query's tail: a sort key, a `LIMIT` and an `OFFSET`,
/// which fold to one value.
fn tails() -> Vec<(&'static str, usize, String)> {
    let mut out = Vec::new();
    let (n, text) = tallest(200, |n| {
        format!("SELECT i FROM t ORDER BY o{}", " BETWEEN o AND o".repeat(n))
    });
    out.push(("a sort key: a chain of BETWEEN", n, text));
    let (n, text) = tallest(200, |n| {
        format!("SELECT i FROM t ORDER BY {}i DESC", "- ".repeat(n))
    });
    out.push(("a sort key: unary `-` nested", n, text));
    let (n, text) = tallest(200, |n| {
        format!("SELECT i FROM t LIMIT 1{}", " + 0".repeat(n))
    });
    out.push(("a LIMIT: a chain of `+`", n, text));
    let (n, text) = tallest(200, |n| {
        format!("SELECT i FROM t LIMIT 1 OFFSET {}0", "- ".repeat(n))
    });
    out.push(("an OFFSET: unary `-` nested", n, text));
    out
}

/// The `DEFAULT` of `ALTER TABLE ... ADD` (`docs/sql-alter-table-plan.md`, section 11): the
/// deepest constant expressions the parser takes there, bound and evaluated once when the
/// plan is made, as a `LIMIT`'s are. Each adds a column of its own to `t`, so they run
/// last, in [`alter_all`].
fn alters() -> Vec<(&'static str, usize, String)> {
    let mut out = Vec::new();
    let (n, text) = tallest(200, |n| {
        format!(
            "ALTER TABLE t ADD d1 INTEGER DEFAULT (0{})",
            " + 0".repeat(n)
        )
    });
    out.push(("an ADD's DEFAULT: a chain of `+`", n, text));
    let (n, text) = tallest(200, |n| {
        format!("ALTER TABLE t ADD d2 INTEGER DEFAULT ({}0)", "- ".repeat(n))
    });
    out.push(("an ADD's DEFAULT: unary `-` nested", n, text));
    let (n, text) = tallest(200, |n| {
        format!(
            "ALTER TABLE t ADD d3 BOOLEAN DEFAULT (TRUE{})",
            " BETWEEN TRUE AND TRUE".repeat(n)
        )
    });
    out.push(("an ADD's DEFAULT: a chain of BETWEEN", n, text));
    out
}

/// The writes (`docs/sql-writes-plan.md`, section 15): the tallest expressions as a
/// value of `VALUES`, as an assignment, as a write's `WHERE`, and in the source query of
/// an `INSERT`, which the parser reaches below the statement. Run after the queries,
/// since they add rows, and the `DELETE` last.
fn writes() -> Vec<(&'static str, usize, String)> {
    let mut out = Vec::new();
    let (n, text) = tallest(200, |n| {
        format!("INSERT INTO t (i) VALUES (0{})", " + 0".repeat(n))
    });
    out.push(("VALUES: a chain of `+`", n, text));
    let (n, text) = tallest(200, |n| {
        format!("INSERT INTO t (i) VALUES ({}0)", "- ".repeat(n))
    });
    out.push(("VALUES: unary `-` nested", n, text));
    let (n, text) = tallest(200, |n| format!("UPDATE t SET i = i{}", " + i".repeat(n)));
    out.push(("an assignment: a chain of `+`", n, text));
    let (n, text) = tallest(200, |n| {
        format!("UPDATE t SET o = o{}", " BETWEEN o AND o".repeat(n))
    });
    out.push(("an assignment: a chain of BETWEEN", n, text));
    let (n, text) = tallest(200, |n| {
        format!("UPDATE t SET i = 0 WHERE {}o", "NOT ".repeat(n))
    });
    out.push(("a write's WHERE: NOT nested", n, text));
    let (n, text) = tallest(200, |n| {
        format!("INSERT INTO t (i) SELECT i{} FROM t", " + i".repeat(n))
    });
    out.push(("a source query: a chain of `+`", n, text));
    let (n, text) = tallest(200, |n| {
        format!(
            "INSERT INTO t (i) SELECT i FROM t WHERE o{}",
            " BETWEEN o AND o".repeat(n)
        )
    });
    out.push(("a source query's WHERE: a chain of BETWEEN", n, text));
    let (n, text) = tallest(200, |n| {
        format!("UPDATE t SET i = 0 ORDER BY i{} LIMIT 1", " + i".repeat(n))
    });
    out.push(("an UPDATE's sort key: a chain of `+`", n, text));
    let (n, text) = tallest(200, |n| {
        format!(
            "UPDATE t SET i = 0 ORDER BY i LIMIT 1 OFFSET 0{}",
            " * 0".repeat(n)
        )
    });
    out.push(("an UPDATE's OFFSET: a chain of `*`", n, text));
    let (n, text) = tallest(200, |n| {
        format!(
            "INSERT INTO t (i) SELECT i FROM t ORDER BY o{} LIMIT 1",
            " BETWEEN o AND o".repeat(n)
        )
    });
    out.push(("a source query's sort key: a chain of BETWEEN", n, text));
    let (n, text) = tallest(200, |n| {
        format!(
            "INSERT INTO t (i) SELECT i FROM t LIMIT {}1",
            "- - ".repeat(n)
        )
    });
    out.push(("a source query's LIMIT: unary `-` nested", n, text));
    let (n, text) = tallest(200, |n| {
        format!("DELETE FROM t WHERE o{}", " BETWEEN o AND o".repeat(n))
    });
    out.push(("a DELETE's WHERE: a chain of BETWEEN", n, text));
    let (n, text) = tallest(200, |n| {
        format!("DELETE FROM t ORDER BY {}i LIMIT 1", "- ".repeat(n))
    });
    out.push(("a DELETE's sort key: unary `-` nested", n, text));
    out
}

/// The text of `plan`, which is not empty: a function of its own, not inlined, so that
/// what it holds is not in `run_all`'s frame, which sits under every phase. The writer
/// does not recurse over an expression, and recurses once a block inside a block.
#[inline(never)]
fn written(plan: &sql::Plan, what: &str) {
    assert!(!plan.to_string().is_empty(), "{what}");
}

/// Whether the measurement's variables leave out the shape `what`, as [`run_all`]
/// reads them.
#[inline(never)]
fn left_out(what: &str) -> bool {
    let only = std::env::var("SQL_DEPTH_ONLY").ok();
    let exact = std::env::var("SQL_DEPTH_EXACT").ok();
    let skip = std::env::var("SQL_DEPTH_SKIP").ok();
    only.as_ref().is_some_and(|o| !what.contains(o.as_str()))
        || exact.as_ref().is_some_and(|e| e != what)
        || skip
            .as_ref()
            .is_some_and(|s| s.split('|').any(|s| s == what))
}

/// Runs each statement in `tx` under `EXPLAIN`, through `execute`: planned as it is, run
/// not at all, its text the rows. A pass of its own after [`run_all`], whose frame is
/// larger than this one's, so that each is planned at no more depth than when it runs.
fn explain_all(tx: &mut Tx<Sim>, statements: &[(&str, usize, String)]) {
    for (what, n, text) in statements {
        if left_out(what) {
            continue;
        }
        if std::env::var("SQL_DEPTH_TRACE").is_ok() {
            eprintln!("PHASE explain run");
        }
        let explained = sql::prepare(&format!("EXPLAIN {text}")).unwrap();
        let result = sql::execute(tx, &explained, &Params::new())
            .unwrap_or_else(|err| panic!("EXPLAIN {what} ({n}): {err:?}"));
        assert!(!result.is_empty() && result.rows_changed() == 0, "{what}");
    }
}

/// Runs each statement in `tx` under `EXPLAIN ESTIMATE`, through `execute`
/// (`docs/sql-estimate-plan.md`, section 10): every block estimated, a length read for each
/// block of one table, its text with the numbers the rows. A pass of its own after
/// [`explain_all`], as that one is after [`run_all`].
fn estimate_all(tx: &mut Tx<Sim>, statements: &[(&str, usize, String)]) {
    for (what, n, text) in statements {
        if left_out(what) {
            continue;
        }
        if std::env::var("SQL_DEPTH_TRACE").is_ok() {
            eprintln!("PHASE estimate run");
        }
        let explained = sql::prepare(&format!("EXPLAIN ESTIMATE {text}")).unwrap();
        let result = sql::execute(tx, &explained, &Params::new())
            .unwrap_or_else(|err| panic!("EXPLAIN ESTIMATE {what} ({n}): {err:?}"));
        assert!(!result.is_empty() && result.rows_changed() == 0, "{what}");
    }
}

/// The shapes planned with every range counted (`docs/sql-counts-plan.md`, section 11), on
/// `c`, two indexes of which, `c_i` and `c_ij`, each answer `i = 0`: so that a count calls
/// into `tables` at every level of subqueries, where `depth`'s other tables, short and of
/// one index or none, would never be counted.
fn counted_statements() -> Vec<(&'static str, usize, String)> {
    let n = 16;
    let mut out = Vec::new();
    // 15 deep: 16 levels, each reading an index, overflow the run on 448 KiB, with no count
    // and before this plan too (`docs/sql-counts-plan.md`, Implementation notes, step 3).
    let (deep, q) = tallest(n - 1, |n| {
        // `id + 0`, so that no index takes the subquery's set: each level reads through
        // the index its `i = 0` picks.
        let open = "SELECT id FROM c WHERE i = 0 AND id + 0 IN (".repeat(n - 1);
        format!("{open}SELECT id FROM c WHERE i = 0{}", ")".repeat(n - 1))
    });
    out.push(("counted: subqueries nested, two candidates each", deep, q));
    let mut q = "SELECT DISTINCT id, i FROM c WHERE i = 0".to_string();
    for _ in 1..n {
        q = format!("SELECT DISTINCT d.id, d.i FROM ({q}) d JOIN c ON c.id = d.id WHERE c.i = 0");
    }
    out.push((
        "counted: subqueries in FROM nested, each a DISTINCT joined",
        n,
        q,
    ));
    let level = |k: usize, inner: &str| {
        format!(
            "SELECT 1 FROM c c{k} JOIN c d{k} ON d{k}.id = c{k}.id WHERE c{k}.i = 0              AND d{k}.i = 0 AND c{k}.id = c{}.id{inner}",
            k - 1
        )
    };
    let mut inner = String::new();
    for k in (1..n).rev() {
        inner = format!(" AND EXISTS ({})", level(k, &inner));
    }
    let q = format!(
        "SELECT c0.id FROM c c0 JOIN c d0 ON d0.id = c0.id WHERE c0.i = 0 AND d0.i = 0{inner}"
    );
    out.push(("counted: EXISTS of joins nested, correlated", n, q));
    let tables = 8;
    let mut q = "SELECT c1.id FROM c c1".to_string();
    for k in 2..=tables {
        q.push_str(&format!(" JOIN c c{k} ON c{k}.id = c{}.id", k - 1));
    }
    let conditions: Vec<String> = (1..=tables).map(|k| format!("c{k}.i = 0")).collect();
    q.push_str(&format!(" WHERE {}", conditions.join(" AND ")));
    out.push((
        "counted: a join of 8 tables, two candidates each",
        tables,
        q,
    ));
    out
}

/// Plans each of `statements` in `tx` with every range counted and each table's read
/// picked by cost (`docs/sql-counts-plan.md`, section 11), writes it, runs it, and plans it
/// under `EXPLAIN ESTIMATE`, its text with the numbers written. A pass of its own after
/// [`estimate_all`], as that one is after [`explain_all`].
fn counted_all(tx: &mut Tx<Sim>, statements: &[(&str, usize, String)]) {
    use crate::sql::plan::{Choices, Counts};
    let choices = Choices {
        counts: Some(Counts::Always),
        ..Choices::default()
    };
    for (what, n, text) in statements {
        if left_out(what) {
            continue;
        }
        if std::env::var("SQL_DEPTH_TRACE").is_ok() {
            trace_shape(what, *n);
            eprintln!("PHASE counted");
        }
        let prepared = sql::prepare(text).unwrap();
        crate::sql::exec::note::counts();
        let plan = sql::create_plan_with(tx, &prepared, &Params::new(), &choices)
            .unwrap_or_else(|err| panic!("{what} ({n}): {err:?}"));
        assert!(
            crate::sql::exec::note::counts() > 0,
            "{what}: nothing counted"
        );
        written(&plan, what);
        if std::env::var("SQL_DEPTH_TRACE").is_ok() {
            eprintln!("PHASE counted run");
        }
        crate::sql::exec::run_held(tx, plan, crate::sql::exec::WALK_FACTOR, u64::MAX)
            .unwrap_or_else(|err| panic!("{what} ({n}): {err:?}"));
        if std::env::var("SQL_DEPTH_TRACE").is_ok() {
            eprintln!("PHASE counted estimate");
        }
        let explained = sql::prepare(&format!("EXPLAIN ESTIMATE {text}")).unwrap();
        let plan = sql::create_plan_with(tx, &explained, &Params::new(), &choices)
            .unwrap_or_else(|err| panic!("EXPLAIN ESTIMATE {what} ({n}): {err:?}"));
        written(&plan, what);
    }
}

/// Analyses every table of `tx`, then plans each of `statements` as chosen, its tables'
/// statistics read (`docs/sql-statistics-plan.md`, section 11), writes it, runs it, and
/// plans it under `EXPLAIN ESTIMATE`: the counts plan's shapes run again with every table
/// analysed, each asserted to read rows from statistics. A pass of its own after
/// [`counted_all`], the last, so that no phase before it reads statistics.
fn analysed_all(tx: &mut Tx<Sim>, statements: &[(&str, usize, String)]) {
    use crate::sql::exec::note;
    let analyze = sql::prepare("ANALYZE").unwrap();
    sql::execute(tx, &analyze, &Params::new()).unwrap();
    for (what, n, text) in statements {
        if left_out(what) {
            continue;
        }
        if std::env::var("SQL_DEPTH_TRACE").is_ok() {
            trace_shape(what, *n);
            eprintln!("PHASE analysed");
        }
        let prepared = sql::prepare(text).unwrap();
        note::analysed_reads();
        let plan = sql::create_plan(tx, &prepared, &Params::new())
            .unwrap_or_else(|err| panic!("{what} ({n}): {err:?}"));
        assert!(note::analysed_reads() > 0, "{what}: no statistics read");
        written(&plan, what);
        if std::env::var("SQL_DEPTH_TRACE").is_ok() {
            eprintln!("PHASE analysed run");
        }
        crate::sql::exec::run_held(tx, plan, crate::sql::exec::WALK_FACTOR, u64::MAX)
            .unwrap_or_else(|err| panic!("{what} ({n}): {err:?}"));
        if std::env::var("SQL_DEPTH_TRACE").is_ok() {
            eprintln!("PHASE analysed estimate");
        }
        let explained = sql::prepare(&format!("EXPLAIN ESTIMATE {text}")).unwrap();
        let plan = sql::create_plan(tx, &explained, &Params::new())
            .unwrap_or_else(|err| panic!("EXPLAIN ESTIMATE {what} ({n}): {err:?}"));
        written(&plan, what);
    }
}

/// The subquery-joins plan's shapes (`docs/sql-subquery-joins-plan.md`, section 17), on
/// `c`: `EXISTS` nested 15 deep, each naming the one around it, every level made a set; 15
/// scalar aggregates in one select list; a
/// `NOT IN` beside the tallest `WHERE`; and a candidate whose equality sits in a chain of
/// 200 `AND`.
fn forced_statements() -> Vec<(&'static str, usize, String)> {
    // 15 deep, every level a set: 16 overflow the run on 448 KiB, as 16 levels each
    // reading an index do (`docs/sql-subquery-joins-plan.md`, step 7's gate);
    // `SQL_DEPTH_NEST` gives another.
    let n = std::env::var("SQL_DEPTH_NEST")
        .ok()
        .and_then(|n| n.parse().ok())
        .unwrap_or(15);
    let mut out = Vec::new();
    let mut inner = String::new();
    for k in (1..n).rev() {
        inner = format!(
            " AND EXISTS (SELECT 1 FROM c c{k} WHERE c{k}.j = c{}.id{inner})",
            k - 1
        );
    }
    out.push((
        "subquery joins: EXISTS nested, each naming the one around it",
        n,
        format!("SELECT c0.id FROM c c0 WHERE c0.i >= 0{inner}"),
    ));
    let items: Vec<String> = (0..n)
        .map(|k| format!("(SELECT count(*) FROM c x{k} WHERE x{k}.j = c.id)"))
        .collect();
    out.push((
        "subquery joins: scalar aggregates in one select list",
        n,
        format!("SELECT {} FROM c", items.join(", ")),
    ));
    let (tall, q) = tallest(127, |n| {
        format!(
            "SELECT c.id FROM c WHERE c.id NOT IN (SELECT x.id FROM c x WHERE x.j = c.i) \
             AND {} >= 0",
            vec!["c.i"; n].join(" + ")
        )
    });
    out.push(("subquery joins: a NOT IN beside the tallest WHERE", tall, q));
    let ands = vec!["x.i >= 0"; 200].join(" AND ");
    out.push((
        "subquery joins: a candidate's equality in a chain of 200 AND",
        200,
        format!("SELECT c.id FROM c WHERE EXISTS (SELECT 1 FROM c x WHERE {ands} AND x.j = c.id)"),
    ));
    out
}

/// Plans each of `statements` in `tx` with every candidate made a join
/// (`docs/sql-subquery-joins-plan.md`, section 17, `Weigh::Always`), each asserted to make
/// one, writes it, runs it, and plans it under `EXPLAIN ESTIMATE`. A pass of its own after
/// [`analysed_all`].
fn forced_all(tx: &mut Tx<Sim>, statements: &[(&str, usize, String)]) {
    use crate::sql::exec::note::{self, Rule};
    use crate::sql::plan::{Choices, Weigh};
    let choices = Choices {
        weigh: Some(Weigh::Always),
        ..Choices::default()
    };
    for (what, n, text) in statements {
        if left_out(what) {
            continue;
        }
        if std::env::var("SQL_DEPTH_TRACE").is_ok() {
            trace_shape(what, *n);
            eprintln!("PHASE forced");
        }
        let prepared = sql::prepare(text).unwrap();
        note::rules();
        let plan = sql::create_plan_with(tx, &prepared, &Params::new(), &choices)
            .unwrap_or_else(|err| panic!("{what} ({n}): {err:?}"));
        let fired = note::rules();
        let made = [Rule::SubSet, Rule::SubAnti, Rule::SubGrouped]
            .iter()
            .any(|r| fired[*r as usize] > 0);
        assert!(made, "{what}: no subquery made a join");
        written(&plan, what);
        if std::env::var("SQL_DEPTH_TRACE").is_ok() {
            eprintln!("PHASE forced run");
        }
        crate::sql::exec::run_held(tx, plan, crate::sql::exec::WALK_FACTOR, u64::MAX)
            .unwrap_or_else(|err| panic!("{what} ({n}): {err:?}"));
        if std::env::var("SQL_DEPTH_TRACE").is_ok() {
            eprintln!("PHASE forced estimate");
        }
        let explained = sql::prepare(&format!("EXPLAIN ESTIMATE {text}")).unwrap();
        let plan = sql::create_plan_with(tx, &explained, &Params::new(), &choices)
            .unwrap_or_else(|err| panic!("EXPLAIN ESTIMATE {what} ({n}): {err:?}"));
        written(&plan, what);
    }
}

/// The heuristics plan's shapes (`docs/sql-heuristics-plan.md`, section 12), on `ct`, 2,048
/// rows of which `i = 0` holds most, an index on `i`, on `(i, j)` and on `t` (TEXT, no
/// prefix, so that a search is priced by its probes): subqueries nested 15 deep, each of
/// one table of three candidates, `t` among them; an ordered read nested 14 deep, each level
/// read in `(i, j)`'s order with its fallback, run with a budget that forces every fallback;
/// and `EXISTS` nested 15 deep, each through a subquery in `FROM` merged into its runs.
fn tuned_statements() -> Vec<(&'static str, usize, String)> {
    let n = 15;
    let mut out = Vec::new();
    let open = "SELECT id FROM ct WHERE i = 0 AND t > 'a' AND id + 0 IN (".repeat(n - 1);
    out.push((
        "tuned: subqueries nested, three candidates each, one TEXT",
        n,
        format!(
            "{open}SELECT id FROM ct WHERE i = 0 AND t > 'a'{}",
            ")".repeat(n - 1)
        ),
    ));
    // 14 deep: 15 levels of an ordered read giving up overflow the run on 448 KiB, and
    // planned with section 6 off in this build they overflow too (3 runs of 3; with it on,
    // 1 of 3): the depth of the read that gives up and sorts, not of the fallback.
    let deep = n - 1;
    let mut q = "SELECT id FROM ct WHERE i = 0 ORDER BY j LIMIT 3".to_string();
    for _ in 1..deep {
        q = format!("SELECT id FROM ct WHERE i = 0 AND id + 0 IN ({q}) ORDER BY j LIMIT 3");
    }
    out.push(("tuned: an ordered read nested, each falling back", deep, q));
    let mut inner = String::new();
    for k in (1..n).rev() {
        inner = format!(
            " AND EXISTS (SELECT 1 FROM (SELECT * FROM ct) c{k} WHERE c{k}.id = c{}.j{inner})",
            k - 1
        );
    }
    out.push((
        "tuned: EXISTS nested, each through a subquery in FROM merged into its runs",
        n,
        format!("SELECT c0.id FROM ct c0 WHERE c0.i >= 0{inner}"),
    ));
    out
}

/// Plans each of `statements` in `tx` as chosen, every section of the heuristics plan on
/// (`docs/sql-heuristics-plan.md`, section 12), writes it, runs it under the one-row budget
/// that reads every fallback, and plans it under `EXPLAIN ESTIMATE`: the ordered read's
/// shape asserted to fall back, the merges' to merge into a run. A pass of its own after
/// [`forced_all`].
fn tuned_all(tx: &mut Tx<Sim>, statements: &[(&str, usize, String)]) {
    use crate::sql::exec::note::{self, Rule};
    for (what, n, text) in statements {
        if left_out(what) {
            continue;
        }
        if std::env::var("SQL_DEPTH_TRACE").is_ok() {
            trace_shape(what, *n);
            eprintln!("PHASE tuned");
        }
        let prepared = sql::prepare(text).unwrap();
        note::rules();
        let plan = sql::create_plan(tx, &prepared, &Params::new())
            .unwrap_or_else(|err| panic!("{what} ({n}): {err:?}"));
        let fired = note::rules();
        if what.contains("falling back") {
            assert!(
                format!("{plan:?}").contains("then: Then"),
                "{what}: no fallback"
            );
        }
        if what.contains("merged into its runs") {
            assert!(
                fired[Rule::FromMergedRun as usize] > 0,
                "{what}: not merged"
            );
        }
        written(&plan, what);
        if std::env::var("SQL_DEPTH_TRACE").is_ok() {
            eprintln!("PHASE tuned run");
        }
        let was = crate::sql::exec::order::budget::set(true);
        let ran = crate::sql::exec::run_held(tx, plan, crate::sql::exec::WALK_FACTOR, u64::MAX);
        crate::sql::exec::order::budget::set(was);
        ran.unwrap_or_else(|err| panic!("{what} ({n}): {err:?}"));
        if std::env::var("SQL_DEPTH_TRACE").is_ok() {
            eprintln!("PHASE tuned estimate");
        }
        let explained = sql::prepare(&format!("EXPLAIN ESTIMATE {text}")).unwrap();
        let plan = sql::create_plan(tx, &explained, &Params::new())
            .unwrap_or_else(|err| panic!("EXPLAIN ESTIMATE {what} ({n}): {err:?}"));
        written(&plan, what);
    }
}

/// The ordered-reads plan's shapes (`docs/sql-ordered-reads-plan.md`, section 16), on `ct`,
/// each nested `n` deep through an `IN` (`SQL_DEPTH_NEST` gives `n`, 15 by default): a join
/// read in its keys' order; a made read in its index's order, each level correlated on the
/// one around it, a scalar (a range on `j` beside, so that the rule's index is `ct_ij`); a compound whose arms take its tail; and a grouping read in its keys'
/// order.
fn in_order_statements() -> Vec<(&'static str, usize, String)> {
    let n = std::env::var("SQL_DEPTH_NEST")
        .ok()
        .and_then(|n| n.parse().ok())
        .unwrap_or(15);
    let mut out = Vec::new();
    let mut q = "SELECT a.id FROM ct a JOIN ct b ON b.id = a.id WHERE a.i = 0 ORDER BY a.j LIMIT 3"
        .to_string();
    for _ in 1..n {
        q = format!(
            "SELECT a.id FROM ct a JOIN ct b ON b.id = a.id WHERE a.i = 0 AND a.id + 0 IN ({q}) \
             ORDER BY a.j LIMIT 3"
        );
    }
    out.push(("in order: a join nested", n, q));
    // A scalar subquery each level, its answer kept by its captured value alone (an `IN`'s is
    // kept by its operand too, and would run again for every row); as deep as the parser
    // takes (12, each level in a comparison and a chain of `AND`), and no more than 11: 12
    // levels overflow the run on 448 KiB, with the plan's sections on and with them off.
    let made = |n: usize| {
        let mut q = format!(
            "(SELECT c{n}.id FROM ct c{n} WHERE c{n}.i = c{}.i AND c{n}.j >= 0 \
             ORDER BY c{n}.j LIMIT 1)",
            n - 1
        );
        for k in (1..n).rev() {
            q = format!(
                "(SELECT c{k}.id FROM ct c{k} WHERE c{k}.i = c{}.i AND c{k}.j >= 0 \
                 AND c{k}.id + 0 >= {q} ORDER BY c{k}.j LIMIT 1)",
                k - 1
            );
        }
        format!("SELECT c0.id FROM ct c0 WHERE c0.i = 0 AND c0.id + 0 >= {q} LIMIT 2")
    };
    let deep = (1..=n.min(11))
        .rev()
        .find(|&m| sql::prepare(&made(m)).is_ok())
        .expect("one level parses");
    out.push((
        "in order: a made read nested, each correlated on the one around it",
        deep,
        made(deep),
    ));
    // No more than 13 deep: 14 levels of arms read in order under their tails overflow the run
    // on 448 KiB, where with the section off (`InOrder::arms`) 14 pass and 15 overflow.
    let arms = n.min(13);
    let mut q = "SELECT j AS k FROM ct WHERE i = 0 UNION ALL SELECT j FROM ct WHERE i = 1 \
                 ORDER BY k LIMIT 3"
        .to_string();
    for _ in 1..arms {
        q = format!(
            "SELECT j AS k FROM ct WHERE i = 0 AND id + 0 IN ({q}) UNION ALL \
             SELECT j FROM ct WHERE i = 1 ORDER BY k LIMIT 3"
        );
    }
    out.push((
        "in order: a compound's arms nested, each taking its tail",
        arms,
        q,
    ));
    // No more than 12 deep: 13 levels of groupings overflow the run on 448 KiB, read in order;
    // with the section off (`InOrder::groups`), the map's, 12 already overflow.
    let groups = n.min(12);
    let mut q = "SELECT j FROM ct WHERE i = 0 GROUP BY j LIMIT 3".to_string();
    for _ in 1..groups {
        q = format!("SELECT j FROM ct WHERE i = 0 AND id + 0 IN ({q}) GROUP BY j LIMIT 3");
    }
    out.push(("in order: a grouping nested", groups, q));
    out
}

/// The new-reads plan's shapes (`docs/sql-new-reads-plan.md`, section 17), on `ct`, each
/// nested `n` deep (`SQL_DEPTH_NEST`, 15 by default) through the value it reads by, so that
/// each level's plan holds the next in that value: a held table keyed by an equality whose
/// value is a correlated scalar subquery, and a table looked up through a value known from
/// the outer row, a correlated scalar subquery's; a grouping by hops nested in its `WHERE`
/// (11 deep); a read of several indexes and a read past a first column, each nested in its
/// `WHERE`; and a lookup read a batch at a time, nested in the `WHERE` of the table before it.
fn new_reads_statements() -> Vec<(&'static str, usize, String)> {
    let n = std::env::var("SQL_DEPTH_NEST")
        .ok()
        .and_then(|n| n.parse().ok())
        .unwrap_or(15);
    let mut out = Vec::new();
    let nested = |join: &str, value: &str, n: usize| {
        let mut q = format!(
            "SELECT a.id FROM ct a JOIN ct b ON {join} = (SELECT {value} FROM ct c \
             WHERE c.i = a.i) WHERE a.id < 3"
        );
        for _ in 1..n {
            q = format!(
                "SELECT a.id FROM ct a JOIN ct b ON {join} = (SELECT {value} FROM ct c \
                 WHERE c.i = a.i AND c.id + 0 IN ({q})) WHERE a.id < 3"
            );
        }
        q
    };
    // As deep as the parser takes, each level a comparison in a chain of `AND`.
    let deep = |join: &str, value: &str| {
        (1..=n)
            .rev()
            .map(|m| (m, nested(join, value, m)))
            .find(|(_, q)| sql::prepare(q).is_ok())
            .expect("one level parses")
    };
    let (m, q) = deep("b.j", "max(c.j)");
    out.push(("new reads: a keyed hold nested in its key's value", m, q));
    let (m, q) = deep("b.i", "min(c.i)");
    out.push(("new reads: a lookup nested in its known value", m, q));
    // A grouping by hops (section 10), its keys after the `WHERE`'s point on `ct_ij`, run with
    // its groups whole and, under the one-row budget, given up onto the map: no more than 11
    // deep, since the map's 12 overflow the run on 448 KiB (stage 7's grouping, above).
    let groups = n.min(11);
    let mut q = "SELECT j FROM ct WHERE i = 0 GROUP BY j LIMIT 3".to_string();
    for _ in 1..groups {
        q = format!("SELECT j FROM ct WHERE i = 0 AND id + 0 IN ({q}) GROUP BY j LIMIT 3");
    }
    out.push(("new reads: a grouping by hops nested", groups, q));
    // A read of several indexes (section 11), an `OR` over `ct_i` and `ct_t`, nested in its
    // `WHERE`.
    let mut q = "SELECT j FROM ct WHERE i = 0 OR t = 'a'".to_string();
    for _ in 1..n {
        q = format!("SELECT j FROM ct WHERE (i = 0 OR t = 'a') AND id + 0 IN ({q})");
    }
    out.push(("new reads: several indexes nested", n, q));
    // A read past a first column (section 12), `ct_ij` past `i`, nested in its `WHERE`.
    let mut q = "SELECT j FROM ct WHERE j = 1".to_string();
    for _ in 1..n {
        q = format!("SELECT j FROM ct WHERE j = 1 AND id + 0 IN ({q})");
    }
    out.push(("new reads: a skip nested", n, q));
    // A lookup read a batch at a time (section 7), `b` looked up through `a.i`, nested in the
    // `WHERE` of the table before it.
    let mut q = "SELECT b.j FROM ct a JOIN ct b ON b.i = a.i WHERE a.id < 3".to_string();
    for _ in 1..n {
        q = format!(
            "SELECT b.j FROM ct a JOIN ct b ON b.i = a.i WHERE a.id < 3 AND a.id + 0 IN ({q})"
        );
    }
    out.push(("new reads: a batched lookup nested", n, q));
    out
}

/// The select item's shape of `docs/sql-rule14-items-plan.md` (section 5), on `ct`: scalar
/// items nested `n` deep (`SQL_DEPTH_NEST`, 15 by default) through an `IN` in the `WHERE`, each
/// level a block that sorts whatever is done (no index holds `a.j + 0`) whose one item,
/// correlated by `j` (no index starts with it), its rule makes a join and its price keeps.
fn items_statements() -> Vec<(&'static str, usize, String)> {
    let n = std::env::var("SQL_DEPTH_NEST")
        .ok()
        .and_then(|n| n.parse().ok())
        .unwrap_or(15);
    let level = |inner: Option<&str>| {
        let within = inner.map_or(String::new(), |q| format!(" WHERE a.id + 0 IN ({q})"));
        format!(
            "SELECT (SELECT count(*) FROM ct c WHERE c.j = a.j) FROM ct a{within} \
             ORDER BY a.j + 0 LIMIT 20"
        )
    };
    let mut q = level(None);
    for _ in 1..n {
        q = level(Some(&q));
    }
    vec![("items: a block that sorts, its item made, nested", n, q)]
}

/// Plans each of `statements` in `tx` as chosen (`docs/sql-rule14-items-plan.md`, section 5),
/// each asserted to make every level's item a join, writes it, runs it, and plans it under
/// `EXPLAIN ESTIMATE`. A pass of its own after [`new_reads_all`].
fn items_all(tx: &mut Tx<Sim>, statements: &[(&str, usize, String)]) {
    use crate::sql::exec::note::{self, Rule};
    for (what, n, text) in statements {
        if left_out(what) {
            continue;
        }
        if std::env::var("SQL_DEPTH_TRACE").is_ok() {
            trace_shape(what, *n);
            eprintln!("PHASE items");
        }
        let prepared = sql::prepare(text).unwrap();
        note::rules();
        let plan = sql::create_plan(tx, &prepared, &Params::new())
            .unwrap_or_else(|err| panic!("{what} ({n}): {err:?}"));
        let fired = note::rules();
        assert_eq!(
            fired[Rule::SubGrouped as usize],
            *n as u64,
            "{what}: an item not made a join"
        );
        written(&plan, what);
        if std::env::var("SQL_DEPTH_TRACE").is_ok() {
            eprintln!("PHASE items run");
        }
        let ran = crate::sql::exec::run_held(tx, plan, crate::sql::exec::WALK_FACTOR, u64::MAX);
        ran.unwrap_or_else(|err| panic!("{what} ({n}): {err:?}"));
        if std::env::var("SQL_DEPTH_TRACE").is_ok() {
            eprintln!("PHASE items estimate");
        }
        let explained = sql::prepare(&format!("EXPLAIN ESTIMATE {text}")).unwrap();
        let plan = sql::create_plan(tx, &explained, &Params::new())
            .unwrap_or_else(|err| panic!("EXPLAIN ESTIMATE {what} ({n}): {err:?}"));
        written(&plan, what);
    }
}

/// Plans each of `statements` in `tx` with the new reads forced, the loops as written and
/// a later table looked up wherever an index answers (`docs/sql-new-reads-plan.md`, section
/// 17), each asserted to read the way its shape says, writes it, runs it (a grouping by hops
/// under the one-row budget too, given up onto the map), and plans it under `EXPLAIN ESTIMATE`.
/// A pass of its own after [`in_order_all`].
fn new_reads_all(tx: &mut Tx<Sim>, statements: &[(&str, usize, String)]) {
    use crate::sql::plan::{Choices, LoopOrder, NewReads, Reads};
    let choices = Choices {
        order: LoopOrder::Written,
        reads: Reads::Lookups,
        new_reads: Some(NewReads {
            margin: false,
            ..NewReads::ALL
        }),
        ..Choices::default()
    };
    // A batch where the lookup is kept by nothing (section 6 would win).
    let batched = Choices {
        new_reads: Some(NewReads {
            margin: false,
            kept: false,
            ..NewReads::ALL
        }),
        ..choices.clone()
    };
    for (what, n, text) in statements {
        if left_out(what) {
            continue;
        }
        if std::env::var("SQL_DEPTH_TRACE").is_ok() {
            trace_shape(what, *n);
            eprintln!("PHASE new reads");
        }
        let choices = match what.contains("batched") {
            true => &batched,
            false => &choices,
        };
        let prepared = sql::prepare(text).unwrap();
        let plan = sql::create_plan_with(tx, &prepared, &Params::new(), choices)
            .unwrap_or_else(|err| panic!("{what} ({n}): {err:?}"));
        let form = format!("{plan:?}");
        let hops = what.contains("by hops");
        let read = match what.contains("keyed") {
            true => form.contains("keyed: Keyed"),
            false if hops => form.contains("hops: Hops"),
            false if what.contains("several indexes") => form.contains("Merged(Merged"),
            false if what.contains("a skip") => form.contains("Skipped(Skipped"),
            false if what.contains("batched") => form.contains("batch: true"),
            false => form.contains("Known(Joining"),
        };
        assert!(read, "{what}: not read the new way");
        written(&plan, what);
        if std::env::var("SQL_DEPTH_TRACE").is_ok() {
            eprintln!("PHASE new reads run");
        }
        // The groups by hops given up onto the map as well, under the one-row budget.
        for one_row in [false, hops] {
            let plan = sql::create_plan_with(tx, &prepared, &Params::new(), choices).unwrap();
            let was = crate::sql::exec::order::budget::set(one_row);
            let ran = crate::sql::exec::run_held(tx, plan, crate::sql::exec::WALK_FACTOR, u64::MAX);
            crate::sql::exec::order::budget::set(was);
            ran.unwrap_or_else(|err| panic!("{what} ({n}): {err:?}"));
        }
        if std::env::var("SQL_DEPTH_TRACE").is_ok() {
            eprintln!("PHASE new reads estimate");
        }
        let explained = sql::prepare(&format!("EXPLAIN ESTIMATE {text}")).unwrap();
        let plan = sql::create_plan_with(tx, &explained, &Params::new(), choices)
            .unwrap_or_else(|err| panic!("EXPLAIN ESTIMATE {what} ({n}): {err:?}"));
        written(&plan, what);
    }
}

/// Plans each of `statements` in `tx` with every read in order taken that the keys allow (the
/// margin off: `docs/sql-ordered-reads-plan.md`, section 16), each asserted to read in an
/// index's order, writes it, runs it under the one-row budget that reads every fallback,
/// and plans it under `EXPLAIN ESTIMATE`. A pass of its own after [`tuned_all`].
fn in_order_all(tx: &mut Tx<Sim>, statements: &[(&str, usize, String)]) {
    use crate::sql::plan::{Choices, InOrder, NewReads};
    // Stage 7's reads: a grouping by hops (`docs/sql-new-reads-plan.md`, section 10) off, which
    // `new_reads_all` runs.
    let choices = Choices {
        in_order: Some(InOrder {
            margin: false,
            ..InOrder::ALL
        }),
        new_reads: Some(NewReads {
            hops: false,
            ..NewReads::ALL
        }),
        ..Choices::default()
    };
    for (what, n, text) in statements {
        if left_out(what) {
            continue;
        }
        if std::env::var("SQL_DEPTH_TRACE").is_ok() {
            trace_shape(what, *n);
            eprintln!("PHASE in order");
        }
        let prepared = sql::prepare(text).unwrap();
        let plan = sql::create_plan_with(tx, &prepared, &Params::new(), &choices)
            .unwrap_or_else(|err| panic!("{what} ({n}): {err:?}"));
        assert!(
            format!("{plan:?}").contains("InIndexOrder"),
            "{what}: not read in order"
        );
        written(&plan, what);
        if std::env::var("SQL_DEPTH_TRACE").is_ok() {
            eprintln!("PHASE in order run");
        }
        let was = crate::sql::exec::order::budget::set(true);
        let ran = crate::sql::exec::run_held(tx, plan, crate::sql::exec::WALK_FACTOR, u64::MAX);
        crate::sql::exec::order::budget::set(was);
        ran.unwrap_or_else(|err| panic!("{what} ({n}): {err:?}"));
        if std::env::var("SQL_DEPTH_TRACE").is_ok() {
            eprintln!("PHASE in order estimate");
        }
        let explained = sql::prepare(&format!("EXPLAIN ESTIMATE {text}")).unwrap();
        let plan = sql::create_plan_with(tx, &explained, &Params::new(), &choices)
            .unwrap_or_else(|err| panic!("EXPLAIN ESTIMATE {what} ({n}): {err:?}"));
        written(&plan, what);
    }
}

/// Binds each query of `statements` in `tx` alone, its reads not chosen
/// (`docs/sql-planner-form-plan.md`, section 12): what is known of its rows (`known::of`,
/// which recurses once a level of subqueries in `FROM`), and each expression of its block,
/// or of each arm of a compound, cloned and moved (`Bound::moved`, a loop). A pass of its
/// own after [`explain_all`], as that one is after [`run_all`].
fn bound_all(tx: &mut Tx<Sim>, statements: &[(&str, usize, String)]) {
    use crate::sql::plan::block::{Block, Blocks};
    for (what, _, text) in statements {
        if left_out(what) {
            continue;
        }
        let prepared = sql::prepare(text).unwrap();
        if !matches!(prepared.statement, sqlparse::ast::Statement::Query(_)) {
            continue;
        }
        if std::env::var("SQL_DEPTH_TRACE").is_ok() {
            eprintln!("PHASE bound");
        }
        let planned = crate::sql::plan::bound_of(tx, &prepared)
            .unwrap_or_else(|err| panic!("{what}: {err:?}"));
        let known = crate::sql::plan::known::of(&planned.blocks);
        assert_eq!(
            known.not_null.len(),
            planned.blocks.output().len(),
            "{what}"
        );
        let blocks: Vec<&Block> = match &planned.blocks {
            Blocks::One(block) => vec![block],
            Blocks::Compound(compound) => compound.arms.iter().collect(),
        };
        for block in blocks {
            let group = block.group.as_ref();
            let values = (block.output.iter().map(|o| &o.value))
                .chain(block.conjuncts.iter().map(|c| &c.bound))
                .chain(
                    group
                        .into_iter()
                        .flat_map(|g| g.keys.iter().map(|k| &k.value)),
                )
                .chain(
                    group
                        .into_iter()
                        .flat_map(|g| g.aggregates.iter().filter_map(|a| a.arg.as_ref())),
                )
                .chain(group.and_then(|g| g.having.as_ref()))
                .chain(block.order.iter().map(|k| &k.value));
            for value in values {
                moved(value);
            }
        }
    }
}

/// `value`, cloned and every position it reads moved one place on, each position it reads
/// then one more: a function of its own, so that the clone is not in [`bound_all`]'s frame.
#[inline(never)]
fn moved(value: &crate::sql::expr::Bound) {
    let mut moved = value.clone();
    moved.moved(&|p| p + 1, None);
    let mut want: Vec<usize> = value.columns().into_iter().map(|p| p + 1).collect();
    let mut got = moved.columns();
    want.sort_unstable();
    got.sort_unstable();
    assert_eq!(got, want);
}

/// Each `ADD` of [`alters`] in `tx`, under `EXPLAIN` and `EXPLAIN ESTIMATE` first, since a
/// run adds its column; then planned, formatted, written, cloned, compared, dropped and
/// run. A phase of its own, the last, not inlined, so that [`run_all`]'s frame holds none
/// of it.
#[inline(never)]
fn alter_all(tx: &mut Tx<Sim>, statements: &[(&str, usize, String)]) {
    let trace = std::env::var("SQL_DEPTH_TRACE").is_ok();
    for (what, n, text) in statements {
        if left_out(what) {
            continue;
        }
        if trace {
            trace_shape(what, *n);
        }
        for explain in ["EXPLAIN", "EXPLAIN ESTIMATE"] {
            let explained = sql::prepare(&format!("{explain} {text}")).unwrap();
            let result = sql::execute(tx, &explained, &Params::new())
                .unwrap_or_else(|err| panic!("{explain} {what} ({n}): {err:?}"));
            assert!(!result.is_empty() && result.rows_changed() == 0, "{what}");
        }
        let prepared = sql::prepare(text).unwrap();
        let plan = sql::create_plan(tx, &prepared, &Params::new())
            .unwrap_or_else(|err| panic!("{what} ({n}): {err:?}"));
        let short = format!("{plan:?}");
        let pretty = format!("{plan:#?}");
        written(&plan, what);
        // The `DEFAULT` folds to one value.
        assert!(pretty.len() > short.len(), "{what}");
        let copy = plan.0.clone();
        assert!(copy == plan.0, "{what}");
        drop(copy);
        drop(plan);
        sql::execute(tx, &prepared, &Params::new())
            .unwrap_or_else(|err| panic!("{what} ({n}): {err:?}"));
    }
}

/// Prints a shape's name, under `SQL_DEPTH_TRACE`: a function of its own, not inlined, so
/// that [`run_all`]'s frame, under every phase, does not hold the format's arguments.
#[inline(never)]
fn trace_shape(what: &str, n: usize) {
    eprintln!("SHAPE {what} ({n})");
}

/// Plans, formats, clones, compares, drops and runs each statement in `tx`.
fn run_all(tx: &mut Tx<Sim>, statements: &[(&str, usize, String)]) {
    let only = std::env::var("SQL_DEPTH_ONLY").ok();
    // A shape named exactly, alone or left out: a stack overflow ends the process at
    // the first shape that overflows, so the margin of the others is measured past it.
    let exact = std::env::var("SQL_DEPTH_EXACT").ok();
    let skip = std::env::var("SQL_DEPTH_SKIP").ok();
    for (what, n, text) in statements {
        if only.as_ref().is_some_and(|o| !what.contains(o.as_str()))
            || exact.as_ref().is_some_and(|e| e != what)
            || skip
                .as_ref()
                .is_some_and(|s| s.split('|').any(|s| s == *what))
        {
            continue;
        }
        let (what, n) = (*what, *n);
        let trace = std::env::var("SQL_DEPTH_TRACE").is_ok();
        let phase = |p: &str| {
            if trace {
                eprintln!("PHASE {p}");
            }
        };
        if trace {
            trace_shape(what, n);
        }
        phase("parse");
        let prepared = sql::prepare(text).unwrap();
        phase("plan");
        let plan = sql::create_plan(tx, &prepared, &Params::new())
            .unwrap_or_else(|err| panic!("{what} ({n}): {err:?}"));
        phase("debug");
        let short = format!("{plan:?}");
        phase("pretty");
        let pretty = format!("{plan:#?}");
        phase("explain");
        written(&plan, what);
        phase("clone");
        // `VALUES` folds its constants whole, to one value, and so do a `LIMIT` and
        // an `OFFSET`.
        let folded =
            what.starts_with("VALUES") || what.contains("LIMIT") || what.contains("OFFSET");
        assert!(
            (folded || short.len() > n) && pretty.len() > short.len(),
            "{what}"
        );
        let copy = plan.0.clone();
        assert!(copy == plan.0, "{what}");
        drop(copy);
        drop(plan);
        phase("run");
        let result = sql::execute(tx, &prepared, &Params::new())
            .unwrap_or_else(|err| panic!("{what} ({n}): {err:?}"));
        // NOT nested an odd number of times keeps no row.
        assert!(result.len() <= 1, "{what}");
    }
}

#[test]
fn the_tallest_trees_fit_on_a_1_mib_stack() {
    let statements = statements();
    let counted = counted_statements();
    let forced = forced_statements();
    let tuned = tuned_statements();
    let in_order = in_order_statements();
    let new_reads = new_reads_statements();
    let items = items_statements();
    let alters = alters();
    let shapes: Vec<(&str, usize)> = statements.iter().map(|(w, n, _)| (*w, *n)).collect();
    // A `DEFAULT`'s expression is parsed as any other, inside the constraint's
    // parentheses.
    let alter_shapes: Vec<(&str, usize)> = alters.iter().map(|(w, n, _)| (*w, *n)).collect();
    assert_eq!(
        alter_shapes,
        [
            ("an ADD's DEFAULT: a chain of `+`", 127),
            ("an ADD's DEFAULT: unary `-` nested", 63),
            ("an ADD's DEFAULT: a chain of BETWEEN", 127),
        ]
    );
    // The parser's limits, as `.claude/rules/sqlparse.md` gives them: a chain of 127
    // binary or keyword operators, 63 nested prefixes, and 31 calls nested; a `LIKE` or
    // a call around a chain takes one level of it. Each chain goes through
    // another function of the binder and the evaluator; `COLLATE` through the binder
    // alone.
    assert_eq!(
        shapes,
        [
            ("a chain of `+`", 127),
            ("a chain of BETWEEN", 127),
            ("NOT nested", 63),
            ("unary `-` nested", 63),
            ("CAST nested", 63),
            ("a chain of `=`", 127),
            ("a chain of IN", 127),
            ("a chain of IN, each list searched", 127),
            ("a chain of IS NULL", 127),
            ("a chain of IS TRUE", 127),
            ("a chain of COLLATE", 127),
            ("a chain of AND", 200),
            ("calls nested", 31),
            ("calls nested as a call's argument", 30),
            ("a call's argument: a chain of `+`", 126),
            ("calls nested as a LIKE's value", 31),
            ("calls nested as a LIKE's pattern", 31),
            ("calls nested as a LIKE's escape", 31),
            ("a LIKE's value: a chain of COLLATE", 126),
            ("a LIKE's pattern: a chain of COLLATE", 126),
            ("a LIKE's escape: a chain of COLLATE", 126),
            ("a LIKE's pattern: CAST nested", 62),
            ("LIKE nested as a LIKE's value", 62),
            ("LIKE nested as a LIKE's pattern", 31),
            ("a sort key: a chain of BETWEEN", 127),
            ("a sort key: unary `-` nested", 63),
            ("a LIMIT: a chain of `+`", 127),
            ("an OFFSET: unary `-` nested", 63),
            ("an aggregate's argument: a chain of `+`", 126),
            ("an aggregate's argument: a chain of `+`", 126),
            ("an aggregate's argument: a chain of BETWEEN", 126),
            ("an aggregate's argument: a chain of BETWEEN", 126),
            ("an aggregate's argument: unary `-` nested", 61),
            ("an aggregate's argument: unary `-` nested", 61),
            ("a chain of `+` of aggregates", 127),
            ("a chain of `+` of aggregates", 127),
            ("a key: a chain of `+`", 127),
            ("a key: a chain of `+`", 127),
            ("a key: a chain of BETWEEN", 127),
            ("a key: a chain of BETWEEN", 127),
            ("a HAVING: a chain of BETWEEN", 127),
            ("a HAVING: a chain of BETWEEN", 127),
            ("a HAVING: NOT nested", 62),
            ("a HAVING: NOT nested", 62),
            (
                "an alias of a chain of `+` in a key, a HAVING and a sort key",
                127
            ),
            (
                "an alias of a chain of `+` in a key, a HAVING and a sort key",
                127
            ),
            ("an alias inside a sort key's chain of `+`", 127),
            ("an alias inside a sort key's chain of `+`", 127),
            ("an alias inside the chains of a key and a HAVING", 125),
            ("an alias inside the chains of a key and a HAVING", 125),
            ("VALUES: a chain of `+`", 127),
            ("VALUES: unary `-` nested", 63),
            ("an assignment: a chain of `+`", 127),
            ("an assignment: a chain of BETWEEN", 127),
            ("a write's WHERE: NOT nested", 63),
            ("a source query: a chain of `+`", 127),
            ("a source query's WHERE: a chain of BETWEEN", 127),
            ("an UPDATE's sort key: a chain of `+`", 127),
            ("an UPDATE's OFFSET: a chain of `*`", 127),
            ("a source query's sort key: a chain of BETWEEN", 127),
            ("a source query's LIMIT: unary `-` nested", 31),
            ("a DELETE's WHERE: a chain of BETWEEN", 127),
            ("a DELETE's sort key: unary `-` nested", 63),
            ("an ON: a chain of BETWEEN", 127),
            ("an ON: NOT nested", 63),
            ("an ON: a chain of `+`", 126),
            ("a LEFT JOIN's ON: unary `-` nested", 62),
            ("a WHERE over two tables: a chain of `=`", 127),
            ("a WHERE over two tables: a chain of BETWEEN", 127),
            ("a WHERE waiting for a group: a chain of `+`", 126),
            (
                "scalar subqueries nested, each naming the statement's column",
                16
            ),
            ("scalar subqueries nested, uncorrelated", 16),
            ("EXISTS nested, uncorrelated", 16),
            ("EXISTS nested, each naming the statement's column", 16),
            ("IN nested, uncorrelated", 16),
            ("IN nested, each naming the statement's column", 16),
            ("ANY nested, uncorrelated", 16),
            ("ALL nested, each naming the statement's column", 16),
            ("ANY nested as a select item, each naming its column", 16),
            ("an ALL's operand: a chain of `+`", 126),
            ("a chain of ANY", 127),
            ("an alias of a chain of ALL in a WHERE's chain", 127),
            ("subqueries in FROM nested", 16),
            ("a chain of `+` inside four subqueries", 124),
            ("an IN's operand: a chain of `+`", 126),
            ("an alias of a chain of `+` in a WHERE's chain", 126),
            ("an alias of a chain of `+` in an ON's chain", 126),
            (
                "an UPDATE: scalar subqueries nested, each naming the target",
                16
            ),
            ("a DELETE: EXISTS nested", 16),
            ("an UPDATE: ALL nested, each naming the target", 16),
            ("a DELETE: ANY nested, each naming the target", 16),
            ("a row `=` of the tallest element", 125),
            ("a row `<` of the tallest element", 125),
            ("a row BETWEEN of the tallest element", 125),
            ("a row IN of the tallest element", 125),
            ("rows nested through a comparison in an element", 30),
            ("a row BETWEEN nested through its operand", 30),
            ("IN of rows nested, uncorrelated", 16),
            ("IN of rows nested, each naming the statement's column", 16),
            ("ALL of rows nested, each naming the statement's column", 16),
            (
                "row subqueries nested, each naming the statement's column",
                15
            ),
            ("row subqueries nested as a select item", 15),
            ("an UPDATE: several columns of the tallest values", 126),
            ("an UPDATE: row subqueries nested in a SET", 15),
            ("a DELETE: IN of rows nested, each naming the target", 16),
            (
                "compounds as scalar subqueries nested, each naming the statement's column",
                16
            ),
            ("compounds in FROM nested", 16),
            (
                "compounds after IN nested, each naming the statement's column",
                16
            ),
            ("compounds nested through the sort key", 16),
            ("a second arm's item: a chain of `+`", 127),
            ("a second arm's WHERE: a chain of `+`", 126),
            ("a compound's sort key: a chain of `+`", 127),
            (
                "an alias of a chain of `+` in a compound's sort key's chain",
                127
            ),
            ("a chain of 2,000 arms", 2_000),
            ("an OR of points of one column", 200),
            ("an OR whose factor is a chain of `+`", 124),
            ("an OR of two arms of chains of `+`, no factor", 124),
            ("EXISTS nested, over an OR of two chains of `+`", 16),
            ("a chain of equalities of two columns", 127),
            ("a HAVING on a key: a constant of a chain of `+`", 126),
            ("a HAVING on a key: a chain of `+` over the key", 126),
            ("a chain of the same aggregate", 127),
            (
                "an alias of a chain of `+` as a DISTINCT's item and a sort key that go",
                127
            ),
            ("two subqueries the same of a chain of `+`", 124),
            ("EXISTS nested, over two subqueries the same", 15),
            ("EXISTS nested, of a DISTINCT and a plain UNION", 16),
            ("a LEFT join dropped, its ON a chain of BETWEEN", 126),
            ("a LEFT join made inner, its WHERE a chain of `+`", 126),
            (
                "subqueries in FROM nested, each sorted, a DISTINCT and a LEFT join",
                16
            ),
            ("a UNION of 2,000 arms of constants", 2_000),
            ("subqueries in FROM nested, each with a WHERE, merged", 16),
            (
                "subqueries in FROM nested, each item `+ 1` of the one below",
                16
            ),
            ("the tallest item named at the top of a WHERE, merged", 126),
            ("the tallest item named inside the tallest chain, left", 126),
            (
                "subqueries in FROM nested, each naming the one below twice",
                16
            ),
            ("a join of 16 subqueries in FROM, merged", 16),
            ("a condition carried through groupings nested", 16),
            ("a condition carried into a compound of 2,000 arms", 2_000),
            (
                "a LEFT-joined subquery merged, its WHERE the tallest chain",
                125
            ),
            ("LIMITs in FROM nested", 16),
            ("LIMITs in FROM nested, each joined", 16),
            ("UNION ALLs in FROM nested, a LIMIT around", 16),
            ("DISTINCTs in FROM nested", 16),
            ("LIMITs in FROM nested, correlated items around", 15),
            ("scalar subqueries nested, each over three LIMITs", 10),
        ]
    );
    // The table, on the test's own thread: only the statements run on the small one.
    let (_c, _magoi, db) = setup_tables("sql_depth");
    let mut tx = db.begin().unwrap();
    for name in ["t", "u"] {
        let create = format!("CREATE TABLE {name} (i INTEGER, o BOOLEAN, s TEXT)");
        let create = sql::prepare(&create).unwrap();
        sql::execute(&mut tx, &create, &Params::new()).unwrap();
        let table = tx.table(name).unwrap().unwrap();
        tx.insert(
            &table,
            &[Value::Integer(0), Value::Boolean(true), Value::text("a")],
        )
        .unwrap();
    }
    // `k`, `t` with `id` its key (`docs/sql-proofs-plan.md`, section 18).
    let create = "CREATE TABLE k (id INTEGER PRIMARY KEY, i INTEGER, o BOOLEAN, s TEXT)";
    let create = sql::prepare(create).unwrap();
    sql::execute(&mut tx, &create, &Params::new()).unwrap();
    let table = tx.table("k").unwrap().unwrap();
    tx.insert(
        &table,
        &[
            Value::Integer(0),
            Value::Integer(0),
            Value::Boolean(true),
            Value::text("a"),
        ],
    )
    .unwrap();
    // `c`, of two indexes that each answer `i = 0`, for the shapes planned with counts.
    for text in [
        "CREATE TABLE c (id INTEGER PRIMARY KEY, i INTEGER, j INTEGER)",
        "CREATE INDEX c_i ON c (i)",
        "CREATE INDEX c_ij ON c (i, j)",
        "INSERT INTO c VALUES (0, 0, 0), (1, 0, 1), (2, 1, 0)",
        // `ct`, for the heuristics plan's shapes: 2,048 rows, `i = 0` in all but the last
        // eighth, `j` the id backwards, `t` one of two TEXT values.
        "CREATE TABLE ct (id INTEGER PRIMARY KEY, i INTEGER, j INTEGER, t TEXT)",
        "CREATE INDEX ct_i ON ct (i)",
        "CREATE INDEX ct_ij ON ct (i, j)",
        "CREATE INDEX ct_t ON ct (t)",
        "INSERT INTO ct VALUES (1, 0, 2048, 'b1'), (2, 0, 2047, 'c2')",
        "INSERT INTO ct SELECT id + 2, i, j - 2, t FROM ct",
        "INSERT INTO ct SELECT id + 4, i, j - 4, t FROM ct",
        "INSERT INTO ct SELECT id + 8, i, j - 8, t FROM ct",
        "INSERT INTO ct SELECT id + 16, i, j - 16, t FROM ct",
        "INSERT INTO ct SELECT id + 32, i, j - 32, t FROM ct",
        "INSERT INTO ct SELECT id + 64, i, j - 64, t FROM ct",
        "INSERT INTO ct SELECT id + 128, i, j - 128, t FROM ct",
        "INSERT INTO ct SELECT id + 256, i, j - 256, t FROM ct",
        "INSERT INTO ct SELECT id + 512, i, j - 512, t FROM ct",
        "INSERT INTO ct SELECT id + 1024, i, j - 1024, t FROM ct",
        "UPDATE ct SET i = 1 WHERE id > 1792",
    ] {
        let statement = sql::prepare(text).unwrap();
        sql::execute(&mut tx, &statement, &Params::new()).unwrap();
    }
    std::thread::scope(|scope| {
        std::thread::Builder::new()
            .stack_size(stack())
            .spawn_scoped(scope, || {
                run_all(&mut tx, &statements);
                explain_all(&mut tx, &statements);
                estimate_all(&mut tx, &statements);
                bound_all(&mut tx, &statements);
                counted_all(&mut tx, &counted);
                analysed_all(&mut tx, &counted);
                forced_all(&mut tx, &forced);
                tuned_all(&mut tx, &tuned);
                in_order_all(&mut tx, &in_order);
                new_reads_all(&mut tx, &new_reads);
                items_all(&mut tx, &items);
                alter_all(&mut tx, &alters);
            })
            .unwrap()
            .join()
            .unwrap();
    });
}
