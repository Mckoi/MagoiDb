//! Names noted until their directory is synced, and undone by a power loss.

use super::*;
use crate::test_support::names::{pending, undo};
use crate::test_support::{TempDir, failing_syncs, synced};

/// Writes a file, as a caller does before it notes or renames it.
fn put(path: &Path, bytes: &[u8]) {
    std::fs::write(path, bytes).unwrap();
}

#[test]
fn a_create_a_rename_and_a_rename_over_a_file_are_each_undone() {
    let dir = TempDir::new("names_undone");
    let at = |name: &str| dir.path().join(name);

    put(&at("made"), b"made");
    created(&at("made"));
    put(&at("a.tmp"), b"a");
    rename(&at("a.tmp"), &at("a")).unwrap();
    put(&at("b"), b"the old b");
    synced::set(&at("b"), 7);
    put(&at("b.tmp"), b"b");
    rename(&at("b.tmp"), &at("b")).unwrap();
    synced::set(&at("b"), 1);
    assert_eq!(pending(dir.path()), vec![at("made"), at("a"), at("b")]);

    undo(dir.path(), || true);
    assert!(!at("made").exists());
    assert!(!at("a").exists());
    assert_eq!(std::fs::read(at("a.tmp")).unwrap(), b"a");
    // The file replaced is back, with its synced length.
    assert_eq!(std::fs::read(at("b")).unwrap(), b"the old b");
    assert_eq!(synced::get(&at("b")), Some(7));
    assert_eq!(std::fs::read(at("b.tmp")).unwrap(), b"b");
    assert!(pending(dir.path()).is_empty());
}

/// A file created, renamed and renamed again goes back to nothing, and a name spared
/// stays.
#[test]
fn changes_are_undone_from_the_last_and_a_spared_one_stays() {
    let dir = TempDir::new("names_undone_in_turn");
    let at = |name: &str| dir.path().join(name);
    put(&at("one"), b"x");
    created(&at("one"));
    rename(&at("one"), &at("two")).unwrap();
    rename(&at("two"), &at("three")).unwrap();
    undo(dir.path(), || true);
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);

    put(&at("kept"), b"x");
    created(&at("kept"));
    undo(dir.path(), || false);
    assert!(at("kept").exists());
    assert!(pending(dir.path()).is_empty());
}

/// Syncing a directory makes the names in it durable, and no others, with syncing off
/// too. One that fails makes none durable. A deletion is never undone.
#[test]
fn a_synced_directory_keeps_its_names() {
    let dir = TempDir::new("names_synced");
    let sub = dir.path().join("sub");
    assert_eq!(create_dirs(&sub).unwrap(), vec![sub.clone()]);
    put(&sub.join("f"), b"f");
    created(&sub.join("f"));

    failing_syncs::fail(&sub);
    assert!(sync_dir(&sub, false).is_err());
    failing_syncs::heal(&sub);
    assert_eq!(pending(&sub), vec![sub.join("f")]);
    sync_dir(&sub, true).unwrap();
    assert!(pending(&sub).is_empty());
    assert_eq!(pending(dir.path()), vec![sub.clone()]);
    sync_dir(dir.path(), false).unwrap();
    assert!(pending(dir.path()).is_empty());

    undo(dir.path(), || true);
    assert!(sub.join("f").exists());
    std::fs::remove_file(sub.join("f")).unwrap();
    undo(dir.path(), || true);
    assert!(!sub.join("f").exists());
}

#[test]
fn directories_made_are_named_from_the_outermost_and_synced() {
    let dir = TempDir::new("names_dirs");
    let (a, b) = (dir.path().join("a"), dir.path().join("a").join("b"));
    assert_eq!(create_dirs(&b).unwrap(), vec![a.clone(), b.clone()]);
    assert!(create_dirs(&b).unwrap().is_empty());
    assert_eq!(pending(dir.path()), vec![a.clone()]);
    assert_eq!(pending(&a), vec![b.clone()]);

    let (c, d) = (dir.path().join("c"), dir.path().join("c").join("d"));
    create_dirs_synced(&d).unwrap();
    assert!(pending(dir.path()).is_empty(), "synced with c");
    assert!(pending(&c).is_empty());
    // Nothing made: its parent is not opened.
    failing_syncs::fail(&c);
    create_dirs_synced(&d).unwrap();
    failing_syncs::heal(&c);
    assert_eq!(dir_of(Path::new("name")), Path::new("."));
}
