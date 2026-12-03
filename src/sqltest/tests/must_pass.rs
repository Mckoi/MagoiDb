//! The cases of `must_fail` written right, so that each failure there is the
//! expectation's and not the script's (section 12); and what `@insert` stored, read
//! back through `Tx::rows`.

use super::support::{assert_passed, run, run_in};
use crate::model::tables::Value;
use crate::sqltest::run::{Env, Options};
use crate::sqltest::value::{Row, parse_row, same_row};

const PASSES: &str = r#"
setup t {
    CREATE TABLE t (a INTEGER PRIMARY KEY, b TEXT);
}

@setup t
test rows-in-any-order {
    SELECT * FROM system.tables;
    @columns schema, name
    @rows {
        '', 't'
        'system', 'tables'
        'system', 'indexes'
        'system', 'statistics'
        'system', 'index_columns'
        'system', 'columns'
    }
}

@setup t
test rows-in-order {
    SELECT * FROM system.tables;
    @rows ordered {
        '', 't'
        'system', 'columns'
        'system', 'index_columns'
        'system', 'indexes'
        'system', 'statistics'
        'system', 'tables'
    }
}

@setup t
test values-with-their-types {
    SELECT * FROM system.index_columns;
    @rows {
        '', 't', 't_pkey', 1, 'a'
    }
    SELECT * FROM system.indexes;
    @columns schema, name, table_name, is_unique, is_primary, is_constraint, has_prefix
    @rows {
        '', 't_pkey', 't', TRUE, TRUE, TRUE, TRUE
    }
}

@setup t
test counts {
    SELECT * FROM system.tables;
    @count 6
    SELECT * FROM system.indexes;
    @columns schema, name, table_name, is_unique, is_primary, is_constraint, has_prefix
    @count 1
}

test no-rows {
    SELECT * FROM system.indexes;
    @rows {}
    SELECT * FROM system.index_columns;
    @rows ordered {
    }
}

test a-statement-that-succeeds {
    CREATE TABLE u (a INTEGER);
}

test an-error-in-full {
    DROP TABLE nope;
               ^^^^
    @error Name NoTable "nope"
}

test an-error-by-its-variant-alone {
    DROP TABLE nope;
    @error Name
}

test an-error-by-its-kind {
    DROP TABLE nope;
    @error Name NoTable
}

test an-error-with-no-span {
    ALTER TABLE t RENAME TO u;
    @error Unsupported "ALTER TABLE ... RENAME"
    @span none
}

@setup t
test rows-changed {
    INSERT INTO t VALUES (1, 'a'), (2, 'b');
    @changed 2
    # With no `@changed`, the count is not checked.
    INSERT INTO t VALUES (3, 'c');
    DELETE FROM t WHERE a > 100;
    @changed 0
    SELECT a FROM t;
    @rows {
        1
        2
        3
    }
}

test a-span-in-bytes {
    DROP TABLE nope;
    @error Name NoTable "nope"
    @span 15..19
}

test the-empty-span-at-the-end {
    @parse
    DROP TABLE;
              ^
    @error Parse
}

test a-span-over-two-lines {
    @parse
    SELECT 'a
           ^^
      b;
^^^^^^^
    @error Parse
}

test a-statement-that-parses {
    @parse
    SELECT * FROM t WHERE a = ?;
}

test the-statements-own-semicolon {
    @parse
    DROP TABLE t;;
}

test a-commit-read-back {
    CREATE TABLE u (a INTEGER);
    @commit
    SELECT * FROM system.tables;
    @count 6
    @commit
    @commit
}

test a-rollback {
    CREATE TABLE u (a INTEGER);
    @rollback
    SELECT * FROM system.tables;
    @count 5
}

test a-commit-and-a-rollback-with-no-transaction-open {
    @rollback
    @commit
    @rollback
    SELECT * FROM system.tables;
    @count 5
}

setup reads {
    CREATE TABLE r (a INTEGER);
    SELECT * FROM system.tables;
}

@setup reads
test a-query-in-a-setup-is-not-checked {
    SELECT * FROM system.tables;
    @count 6
}

test a-refused-statement-leaves-the-transaction-open {
    CREATE TABLE u (a INTEGER);
    DROP TABLE nope;
    @error Name
    SELECT * FROM system.tables;
    @count 6
}

@skip "a reason"
test a-skipped-test {
    DROP TABLE nope;
}

test params-where-none-are-taken {
    @params 1, :a = 'x'
    SELECT * FROM system.tables;
    @error Parameter Unused ?1
    @params :a = 'x'
    SELECT * FROM system.tables;
    @error Parameter Unused :a
    @span none
    @params 1
    SELECT * FROM system.tables;
    @error Parameter
    @span none
    @params 1
    SELECT * FROM system.tables;
    @error Parameter Unused
    @span none
    SELECT ?2 FROM system.tables;
           ^^
    @error Parameter NoValue
}

test types-in-columns {
    SELECT * FROM system.tables;
    @columns schema TEXT, name TEXT
    @count 5
    SELECT * FROM system.tables;
    @columns schema, name
    @count 5
}

setup filled {
    CREATE TABLE f (a INTEGER, b TEXT, c REAL, d BLOB, e BOOLEAN);
    @insert f {
        1, 'one', 1.5, x'01', TRUE
        2, NULL, -NaN, x'', FALSE
    }
}

@setup filled
test inserted-in-a-setup {
    SELECT * FROM system.tables;
    @count 6
}

test inserted-in-a-test {
    CREATE TABLE g (a INTEGER, b TEXT);
    @insert g {
        1, 'two
lines'
    }
    @commit
    @insert g {
        2, ''
    }
}
"#;

#[test]
fn every_case_written_right_passes() {
    let mut env = Env::new("sqltest-must-pass");
    let run = run_in(&mut env, PASSES, &Options::default());
    assert_passed(&run, 25);
    assert_eq!(
        run.skipped,
        [("a-skipped-test".to_string(), "a reason".to_string())]
    );

    // What `@insert` stored, read back through the Rust API.
    let rows_of = |test: &str, table: &str| -> Vec<Row> {
        let (_, partition) = run
            .partitions
            .iter()
            .find(|(t, _)| t == test)
            .expect("the test made a partition");
        let db = env.db(partition);
        let tx = db.begin().unwrap();
        let table = tx.table(table).unwrap().expect("the table");
        tx.rows(&table, 0)
            .unwrap()
            .map(|row| row.unwrap().1)
            .collect()
    };
    let expected =
        |rows: &[&str]| -> Vec<Row> { rows.iter().map(|r| parse_row(r).unwrap()).collect() };
    let check = |got: Vec<Row>, expected: Vec<Row>| {
        assert_eq!(got.len(), expected.len(), "{got:?}");
        for (g, e) in got.iter().zip(&expected) {
            assert!(same_row(g, e), "{g:?} against {e:?}");
        }
    };
    check(
        rows_of("inserted-in-a-setup", "f"),
        expected(&["1, 'one', 1.5, x'01', TRUE", "2, NULL, -NaN, x'', FALSE"]),
    );
    let g = rows_of("inserted-in-a-test", "g");
    check(g.clone(), expected(&["1, 'two\nlines'", "2, ''"]));
    assert_eq!(g[0][1], Value::text("two\nlines"));
}

/// A file of `@parse` steps alone makes no cluster.
#[test]
fn parse_steps_make_no_cluster() {
    let mut env = Env::new("sqltest-parse-only");
    let script = "test a {\n    @parse\n    SELECT 1 FROM t;\n}\n\ntest b {\n    @parse\n    SELECT FROM;\n    @error Parse\n}\n";
    let run = run_in(&mut env, script, &Options::default());
    assert_passed(&run, 2);
    assert!(!env.has_cluster());
    assert!(run.partitions.is_empty());
}

/// `SQLTEST`'s text selects the tests whose `<folder>/<file>::<test>` holds it.
#[test]
fn a_filter_selects_tests() {
    let script = "test one {\n    @parse\n    SELECT 1 FROM t;\n}\n\ntest two {\n    @parse\n    SELECT FROM;\n}\n";
    let options = |filter: &str| Options {
        filter: Some(filter.to_string()),
        bless: false,
    };
    let mut env = Env::new("sqltest-filter");
    assert_eq!(run_in(&mut env, script, &options("one")).passed, ["one"]);
    assert_eq!(
        run_in(&mut env, script, &options("test/script::")).passed,
        ["one"]
    );
    let two = run_in(&mut env, script, &options("::two"));
    assert!(two.passed.is_empty());
    assert_eq!(two.failures.len(), 1);
    assert!(
        run_in(&mut env, script, &options("three"))
            .passed
            .is_empty()
    );
    assert_eq!(run(script).failures.len(), 1);
}
