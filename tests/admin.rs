//! The `admin` binary (`src/bin/admin.rs`) run as a process: the report of a system's space,
//! the restart of a stopped group, how long old versions are kept, and the command lines it
//! refuses.

use std::path::PathBuf;
use std::process::Command;

use magoidb::engine::{Engine, LocalConfig, RecordKey, TreeCaps};
use magoidb::model;

/// A new system with one partition, `db`, that has `versions` versions.
fn system(name: &str, versions: u64) -> PathBuf {
    let name = format!("{name}-{}", std::process::id());
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(name);
    let _ = std::fs::remove_dir_all(&dir);
    let config = LocalConfig {
        registry: model::registry(),
        ..LocalConfig::single()
    };
    let engine = Engine::local(&dir, config).unwrap();
    engine
        .create_partition("db", model::named::KIND, TreeCaps::DEFAULT)
        .unwrap();
    let db = engine.partition("db").unwrap();
    for n in 0..versions {
        let mut tx = model::named::begin(&db).unwrap();
        tx.put(RecordKey::from_u128(1), &n.to_le_bytes()).unwrap();
        tx.commit().unwrap();
    }
    dir
}

/// Runs `admin` with `args`. Returns its exit code and what it printed, errors included.
fn admin(args: &[&str]) -> (i32, String) {
    let ran = Command::new(env!("CARGO_BIN_EXE_admin"))
        .args(args)
        .output()
        .unwrap();
    let text = [ran.stdout, ran.stderr].concat();
    let text = String::from_utf8(text).unwrap();
    (ran.status.code().unwrap(), text)
}

#[test]
fn space_reports_and_restarts() {
    let dir = system("admin-space", 0);
    let path = dir.to_str().unwrap();

    let (code, text) = admin(&["space", path]);
    assert_eq!(code, 0, "{text}");
    assert!(text.contains("partition db (group 1)"), "{text}");
    assert!(text.contains("given back so far"), "{text}");

    let (code, text) = admin(&["space", path, "--restart", "1"]);
    assert_eq!(code, 1, "{text}");
    assert!(text.contains("group 1 is not stopped"), "{text}");

    for (args, why) in [
        (&["space", path, "--restart"][..], "--restart needs a group"),
        (&["space", path, "--restart", "one"], "bad --restart one"),
        (&["space", path, "1"], "unexpected argument 1"),
        (
            &["shape", path, "--restart", "1"],
            "unexpected argument --restart",
        ),
    ] {
        let (code, text) = admin(args);
        assert_eq!(code, 2, "{text}");
        assert!(text.contains(why), "{text}");
    }
    let (code, text) = admin(&["space", dir.join("missing").to_str().unwrap()]);
    assert_eq!(code, 1, "{text}");
    std::fs::remove_dir_all(&dir).unwrap();
}

/// A change is only described until `--yes` makes it. It then holds at every later start, for
/// the partitions made later too.
#[test]
fn retention_is_told_and_changed() {
    let dir = system("admin-retention", 5);
    let path = dir.to_str().unwrap();
    let ran = |args: &[&str]| {
        let (code, text) = admin(&[&["retention", path], args].concat());
        assert_eq!(code, 0, "{text}");
        text
    };
    let all = "partition db: every version\n  all 5 versions so far are kept\n";
    let first = ran(&[]);
    assert_eq!(
        first,
        format!("{all}partitions made later: every version\n")
    );
    let window = &["--versions", "90d", "--at-least", "3"][..];
    let told = ran(window);
    let new = "versions for 90 days, 3 at least";
    assert!(told.contains(&format!("partition db: {new}\n")), "{told}");
    assert!(told.contains("Nothing was changed"), "{told}");
    assert_eq!(ran(&[]), first);
    let made = ran(&[window, &["--yes"]].concat());
    assert!(
        made.ends_with("Changed. No version is dropped now.\n"),
        "{made}"
    );
    let now = ran(&[]);
    assert!(now.contains(&format!("partition db: {new}\n")), "{now}");
    assert!(now.contains(&format!("made later: {new}\n")), "{now}");
    let one = ran(&["--partition", "db", "--versions", "forever", "--yes"]);
    assert!(one.contains("partition db: every version"), "{one}");
    assert!(!one.contains("made later"), "{one}");
    assert!(ran(&[]).contains(&format!("made later: {new}\n")));

    let kept = ran(&["--versions", "90d", "--snapshots", "1d:180d", "--yes"]);
    let daily = format!("{new}; a snapshot every 24 hours for 180 days, 10 at least");
    assert!(kept.contains(&format!("partition db: {daily}\n")), "{kept}");
    assert!(kept.contains(&format!("made later: {daily}\n")), "{kept}");
    assert!(ran(&[]).contains(&format!("partition db: {daily}\n")));
    // A rule that has no effect yet is shown too.
    let saved = ran(&["--versions", "forever", "--yes"]);
    let rule = "3 at least; a snapshot every 24 hours for 180 days, 10 at least";
    let rule = format!("partition db: every version (once a time is set: {rule})\n");
    assert!(saved.contains(&rule), "{saved}");
    assert!(ran(&[]).contains(&rule));
    ran(&["--versions", "90d", "--yes"]);
    let none = ran(&["--snapshots", "none", "--yes"]);
    assert!(none.contains(&format!("partition db: {new}\n")), "{none}");

    let failed: [(&[&str], i32, &str); 9] = [
        (
            &["--versions", "90d", "--versions", "30d"],
            2,
            "--versions is given twice",
        ),
        (&["--snapshots", "5m:9d"], 1, "60 minutes"),
        (&["--snapshots", "daily"], 2, "daily is no rule"),
        (&["--versions", "5m"], 1, "24 hours"),
        (&["--partition", "none"], 1, "no such partition"),
        (&["--versions", "90"], 2, "90 is no window"),
        (&["--at-least", "few"], 2, "bad --at-least few"),
        (&["--yes"], 2, "--yes needs"),
        (&["db"], 2, "unexpected argument db"),
    ];
    for (args, code, why) in failed {
        let (exit, text) = admin(&[&["retention", path], args].concat());
        assert_eq!(exit, code, "{text}");
        assert!(text.contains(why), "{text}");
    }
    std::fs::remove_dir_all(&dir).unwrap();
}
