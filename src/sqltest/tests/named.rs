//! Named transactions (section 6): commits that must fail, each failure asserted, and
//! the same cases written right; the rejection's detail read, written and matched part
//! by part; the ids reserved before a test's first `@begin`, seen by where each commit
//! landed; and a statement in a named transaction blessed in place.

use super::support::{assert_passed, failure, parse, problem, run, run_in};
use crate::sqltest::bless::bless;
use crate::sqltest::format::{Rejected, Step, TableRef};
use crate::sqltest::report::{Problem, write_rejected};
use crate::sqltest::run::{Env, NamedCommit, Options, rejection_matches};

/// Tables `t` (a primary key and a unique key) and `u`, the same in both scripts.
const SETUP: &str = r#"
setup t-u {
    CREATE TABLE t (id INTEGER PRIMARY KEY, k TEXT UNIQUE);
    CREATE TABLE u (a INTEGER);
}
"#;

/// Every test fails.
const FAILS: &str = r#"
@setup t-u
test not-rejected {
    @begin a
    @in a
    CREATE TABLE x (a INTEGER);
    @commit a rejected
}

@setup t-u
test rejected-where-it-should-succeed {
    @begin a
    @begin b
    @in a
    CREATE INDEX i ON t (k);
    @in b
    CREATE INDEX j ON u (a);
    @commit a
    @commit b
}

@setup t-u
test another-kind {
    @begin a
    @begin b
    @in a
    CREATE INDEX i ON t (k);
    @in b
    CREATE INDEX j ON u (a);
    @commit a
    @commit b rejected constraint
}

@setup t-u
test another-table {
    @begin a
    @begin b
    @in a
    CREATE INDEX i ON t (k);
    @in b
    CREATE INDEX j ON u (a);
    @commit a
    @commit b rejected serialization t
}

@setup t-u
test another-index {
    @begin a
    @begin b
    @in a
    @insert t {
        1, 'k'
    }
    @in b
    @insert t {
        2, 'k'
    }
    @commit a
    @commit b rejected constraint t index 1
}

@setup t-u
test another-row {
    @begin a
    @begin b
    @in a
    @insert t {
        1, 'k'
    }
    @in b
    @insert t {
        2, 'k'
    }
    @commit a
    @commit b rejected constraint t index 2 row 3
}

@setup t-u
test another-reason {
    @begin a
    @begin b
    @in a
    CREATE INDEX i ON t (k);
    @in b
    CREATE INDEX j ON u (a);
    @commit a
    @commit b rejected Stale
}

@setup t-u
test b-sees-what-a-did {
    @begin a
    @begin b
    @in a
    CREATE TABLE x (a INTEGER);
    @in b
    SELECT name FROM system.tables WHERE schema = '';
    @rows {
        't'
        'u'
        'x'
    }
    @rollback a
    @rollback b
}

@setup t-u
test the-unnamed-transaction-sees-what-a-did {
    @begin a
    @in a
    CREATE TABLE x (a INTEGER);
    SELECT name FROM system.tables WHERE schema = '';
    @rows {
        't'
        'u'
        'x'
    }
    @rollback a
}

@setup t-u
test the-commit-at-the-end-rejected {
    CREATE INDEX i ON t (k);
    @begin a
    @in a
    CREATE INDEX j ON u (a);
    @commit a
}

@setup t-u
test an-insert-in-a-named-transaction {
    @begin a
    @in a
    @insert u {
        'x'
    }
    @commit a
}
"#;

#[test]
fn commits_and_steps_that_fail() {
    let run = run(&format!("{SETUP}{FAILS}"));
    assert!(run.passed.is_empty(), "passed: {:?}", run.passed);
    assert_eq!(run.failures.len(), 11, "{:#?}", run.failures);
    let rejection = |test: &str| match problem(&run, test).1 {
        Problem::Rejection { expected, got } => (expected.as_str(), got.as_str()),
        other => panic!("{test}: {other:?}"),
    };

    assert_eq!(
        problem(&run, "not-rejected"),
        (
            12,
            &Problem::NotRejected {
                expected: "rejected".to_string()
            }
        )
    );
    assert_eq!(failure(&run, "not-rejected").step, "@commit a rejected");
    assert_eq!(
        problem(&run, "rejected-where-it-should-succeed"),
        (
            24,
            &Problem::Commit("rejected serialization catalog".to_string())
        )
    );
    assert_eq!(
        rejection("another-kind"),
        ("rejected constraint", "rejected serialization catalog")
    );
    assert_eq!(
        failure(&run, "another-kind").step,
        "@commit b rejected constraint"
    );
    assert_eq!(
        rejection("another-table"),
        ("rejected serialization t", "rejected serialization catalog")
    );
    assert_eq!(
        rejection("another-index"),
        (
            "rejected constraint t index 1",
            "rejected constraint t index 2 row 2"
        )
    );
    assert_eq!(
        rejection("another-row"),
        (
            "rejected constraint t index 2 row 3",
            "rejected constraint t index 2 row 2"
        )
    );
    assert_eq!(
        rejection("another-reason"),
        ("rejected Stale", "rejected serialization catalog")
    );

    // A statement runs in the transaction `@in` names, and one without runs in the
    // unnamed transaction: neither sees `x`, which only `a` made.
    for test in [
        "b-sees-what-a-did",
        "the-unnamed-transaction-sees-what-a-did",
    ] {
        match problem(&run, test).1 {
            Problem::Rows {
                missing,
                unexpected,
            } => {
                assert_eq!(missing, &["'x'"], "{test}");
                assert!(unexpected.is_empty(), "{test}");
            }
            other => panic!("{test}: {other:?}"),
        }
    }
    assert!(
        failure(&run, "b-sees-what-a-did")
            .step
            .starts_with("    @in b\n"),
        "{:?}",
        failure(&run, "b-sees-what-a-did").step
    );

    // The unnamed transaction began before `a`, and its commit at the end of the test
    // is refused beside `a`'s change of schema.
    let end = failure(&run, "the-commit-at-the-end-rejected");
    assert_eq!(end.step, "the commit at the end of the test");
    assert_eq!(
        end.problem,
        Problem::Commit("rejected serialization catalog".to_string())
    );

    match problem(&run, "an-insert-in-a-named-transaction").1 {
        Problem::Insert(why) => assert!(why.contains("WrongValue"), "{why}"),
        other => panic!("{other:?}"),
    }
    let report = failure(&run, "another-row").to_string();
    assert!(
        report.contains(
            "the commit was rejected constraint t index 2 row 2, where it was to be \
             rejected constraint t index 2 row 3"
        ),
        "{report}"
    );
}

/// The cases of `FAILS` written right.
const PASSES: &str = r#"
@setup t-u
test committed {
    @begin a
    @in a
    CREATE TABLE x (a INTEGER);
    @commit a
    SELECT name FROM system.tables WHERE schema = '';
    @rows {
        't'
        'u'
        'x'
    }
}

@setup t-u
test any-rejection {
    @begin a
    @begin b
    @in a
    CREATE INDEX i ON t (k);
    @in b
    CREATE INDEX j ON u (a);
    @commit a
    @commit b rejected
}

@setup t-u
test a-serialization-failure {
    @begin a
    @begin b
    @in a
    CREATE INDEX i ON t (k);
    @in b
    CREATE INDEX j ON u (a);
    @commit a
    @commit b rejected serialization
}

@setup t-u
test the-catalog-and-its-row {
    @begin a
    @begin b
    @in a
    CREATE INDEX i ON t (k);
    @in b
    CREATE INDEX j ON u (a);
    @commit a
    @commit b rejected serialization catalog row 0
}

@setup t-u
test a-constraint-by-its-table {
    @begin a
    @begin b
    @in a
    @insert t {
        1, 'k'
    }
    @in b
    @insert t {
        2, 'k'
    }
    @commit a
    @commit b rejected constraint t
}

@setup t-u
test a-constraint-by-its-index {
    @begin a
    @begin b
    @in a
    @insert t {
        1, 'k'
    }
    @in b
    @insert t {
        2, 'k'
    }
    @commit a
    @commit b rejected constraint t index 2
}

@setup t-u
test a-constraint-in-full {
    @begin a
    @begin b
    @in a
    @insert t {
        1, 'k'
    }
    @in b
    @insert t {
        2, 'k'
    }
    @commit a
    @commit b rejected constraint t index 2 row 2
}

@setup t-u
test b-sees-its-own-work {
    @begin a
    @begin b
    @in a
    CREATE TABLE x (a INTEGER);
    @in b
    CREATE TABLE y (a INTEGER);
    @in b
    SELECT name FROM system.tables WHERE schema = '';
    @rows {
        't'
        'u'
        'y'
    }
    @rollback a
    @rollback b
}

@setup t-u
test the-commit-at-the-end-goes-through {
    CREATE TABLE x (a INTEGER);
    @begin a
    @in a
    @insert u {
        1
    }
    @commit a
}

@setup t-u
test a-table-dropped-is-named-from-the-base {
    @begin a
    @begin b
    @in a
    DROP TABLE u;
    @in b
    @insert u {
        1
    }
    @commit a
    @commit b rejected serialization u row 0
}

# The unnamed transaction is open when the ids are reserved, so the lease commits
# come after its base: its change of schema is merged beside them.
@setup t-u
test a-change-of-schema-beside-the-leases {
    CREATE INDEX i ON t (k);
    @begin a
    @rollback a
}

test a-table-named-catalog {
    CREATE TABLE "catalog" (a INTEGER);
    @commit
    @begin a
    @begin b
    @in a
    DROP TABLE "catalog";
    @in b
    @insert "catalog" {
        1
    }
    @commit a
    @commit b rejected serialization "catalog" row 0
}
"#;

#[test]
fn commits_and_steps_written_right() {
    let run = run(&format!("{SETUP}{PASSES}"));
    assert_passed(&run, 12);
}

/// A rejection matched part by part, given directly: no script makes a rejection other
/// than a serialization failure or a constraint violation on a `tables` partition, so
/// `Other`'s exact match is tested here.
#[test]
fn rejections_are_matched_part_by_part() {
    let t = || Some(TableRef::Name("t".into()));
    let serialization = |table, row| Rejected::Serialization { table, row };
    let constraint = |table, index, row| Rejected::Constraint { table, index, row };
    let got_row = serialization(t(), Some(3));
    let got_catalog = serialization(Some(TableRef::Catalog), Some(0));
    let got_key = constraint(t(), Some(2), Some(5));
    let stale = Rejected::Other("Stale".into());
    let cases: &[(Rejected, &Rejected, bool)] = &[
        (Rejected::Any, &got_row, true),
        (Rejected::Any, &stale, true),
        (serialization(None, None), &got_row, true),
        (serialization(t(), None), &got_row, true),
        (serialization(t(), Some(3)), &got_row, true),
        (serialization(t(), Some(0)), &got_row, false),
        (
            serialization(Some(TableRef::Name("u".into())), None),
            &got_row,
            false,
        ),
        (serialization(Some(TableRef::Id(1)), None), &got_row, false),
        (
            serialization(Some(TableRef::Catalog), None),
            &got_catalog,
            true,
        ),
        (
            serialization(Some(TableRef::Catalog), Some(0)),
            &got_catalog,
            true,
        ),
        (
            serialization(Some(TableRef::Name("catalog".into())), None),
            &got_catalog,
            false,
        ),
        (serialization(None, None), &got_key, false),
        (constraint(None, None, None), &got_key, true),
        (constraint(t(), Some(2), None), &got_key, true),
        (constraint(t(), Some(2), Some(5)), &got_key, true),
        (constraint(t(), Some(1), None), &got_key, false),
        (constraint(t(), Some(2), Some(4)), &got_key, false),
        (constraint(None, None, None), &got_row, false),
        (Rejected::Other("Stale".into()), &stale, true),
        (Rejected::Other("Busy".into()), &stale, false),
        (Rejected::Other("Stale".into()), &got_row, false),
        (serialization(None, None), &stale, false),
    ];
    for (expected, got, matches) in cases {
        assert_eq!(
            rejection_matches(expected, got),
            *matches,
            "{expected:?} against {got:?}"
        );
    }
}

/// Each form of the detail read, and written back to the same text.
#[test]
fn rejections_are_read_and_written() {
    let cases: &[(&str, Rejected)] = &[
        ("rejected", Rejected::Any),
        (
            "rejected serialization",
            Rejected::Serialization {
                table: None,
                row: None,
            },
        ),
        (
            "rejected serialization catalog",
            Rejected::Serialization {
                table: Some(TableRef::Catalog),
                row: None,
            },
        ),
        (
            "rejected serialization \"catalog\" row 0",
            Rejected::Serialization {
                table: Some(TableRef::Name("catalog".into())),
                row: Some(0),
            },
        ),
        (
            "rejected serialization \"my table\" row 7",
            Rejected::Serialization {
                table: Some(TableRef::Name("my table".into())),
                row: Some(7),
            },
        ),
        (
            "rejected serialization #12",
            Rejected::Serialization {
                table: Some(TableRef::Id(12)),
                row: None,
            },
        ),
        (
            "rejected constraint",
            Rejected::Constraint {
                table: None,
                index: None,
                row: None,
            },
        ),
        (
            "rejected constraint t index 2",
            Rejected::Constraint {
                table: Some(TableRef::Name("t".into())),
                index: Some(2),
                row: None,
            },
        ),
        (
            "rejected constraint t index 2 row 3",
            Rejected::Constraint {
                table: Some(TableRef::Name("t".into())),
                index: Some(2),
                row: Some(3),
            },
        ),
        ("rejected Stale", Rejected::Other("Stale".into())),
        (
            "rejected Conflict([])",
            Rejected::Other("Conflict([])".into()),
        ),
    ];
    for (text, rejected) in cases {
        let script = parse(&format!(
            "test t {{\n    @begin a\n    @commit a {text}\n}}\n"
        ));
        match &script.tests[0].steps[1] {
            Step::Commit {
                rejected: Some(got),
                ..
            } => assert_eq!(got, rejected, "{text}"),
            other => panic!("{text}: {other:?}"),
        }
        assert_eq!(write_rejected(rejected), *text);
    }
    // The catalog's row, always 0, is not written.
    assert_eq!(
        write_rejected(&Rejected::Serialization {
            table: Some(TableRef::Catalog),
            row: Some(0)
        }),
        "rejected serialization catalog"
    );
}

/// Before the test's first `@begin`, ids are leased for every table on the head, so
/// that an insert in a named transaction leases none in a commit of its own: the
/// first of two commits lands on the head it began from. A table made after that
/// `@begin` has no ids reserved, and its first insert leases them in a commit of its
/// own, which moves the head.
const RESERVED: &str = r#"
@setup t-u
test two-inserts {
    @begin a
    @begin b
    @in a
    @insert u {
        1
    }
    @in b
    @insert u {
        2
    }
    @commit a
    @commit b
}

test a-table-made-and-committed-before {
    CREATE TABLE v (a INTEGER);
    @commit
    @begin a
    @in a
    @insert v {
        1
    }
    @commit a
}

test a-table-made-after-the-first-begin {
    @begin a
    @in a
    CREATE TABLE v (a INTEGER);
    @commit a
    @begin b
    @in b
    @insert v {
        1
    }
    @commit b
}
"#;

#[test]
fn ids_are_reserved_before_the_first_begin() {
    let run = run(&format!("{SETUP}{RESERVED}"));
    assert_passed(&run, 3);
    let commit = |test: &str, name: &str| -> NamedCommit {
        run.commits
            .iter()
            .find(|c| c.test == test && c.name == name)
            .unwrap_or_else(|| panic!("{test} {name}: {:#?}", run.commits))
            .clone()
    };
    let lands_on_its_base = |c: &NamedCommit| c.head == Some(c.base + 1);

    let a = commit("two-inserts", "a");
    let b = commit("two-inserts", "b");
    assert!(lands_on_its_base(&a), "{a:?}");
    assert_eq!(b.base, a.base, "{b:?}");
    assert_eq!(b.head, a.head.map(|h| h + 1), "{b:?}");

    let a = commit("a-table-made-and-committed-before", "a");
    assert!(lands_on_its_base(&a), "{a:?}");

    // Pinned as what it does: the lease is a commit between `b`'s begin and its
    // commit.
    let b = commit("a-table-made-after-the-first-begin", "b");
    assert_eq!(b.head, Some(b.base + 2), "{b:?}");
}

/// A statement in a named transaction is blessed in place, its `@in` kept.
#[test]
fn a_statement_in_a_named_transaction_is_blessed() {
    let before = r#"test t {
    @begin a
    @in a
    CREATE TABLE x (a INTEGER);
    @in a
    SELECT name FROM system.tables WHERE schema = '';
    @bless
    @commit a
}
"#;
    let after = r#"test t {
    @begin a
    @in a
    CREATE TABLE x (a INTEGER);
    @in a
    SELECT name FROM system.tables WHERE schema = '';
    @columns name TEXT
    @rows {
        'x'
    }
    @commit a
}
"#;
    let mut env = Env::new("sqltest-named-bless");
    let options = Options {
        filter: None,
        bless: true,
    };
    let run = run_in(&mut env, before, &options);
    assert!(run.failures.is_empty(), "{:#?}", run.failures);
    let blessed =
        bless(before, &parse(before), &run.blessings).unwrap_or_else(|why| panic!("{why}"));
    assert_eq!(blessed, after);
    assert_passed(&run_in(&mut env, &blessed, &Options::default()), 1);
}
