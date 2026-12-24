//! The files of links: written, scanned from any id, brought together, and damaged.

use std::collections::BTreeMap;

use crate::reclaim::links::{Link, LinkFile, Merged, Position};
use crate::test_support::{Rng, TempDir};
use crate::wire::Time;

fn position(through: u64) -> Position {
    Position {
        through,
        root: Some(u128::MAX - 7),
        version: through / 2,
        line: 99,
        time: Time(through * 1000),
        changes: through / 3,
    }
}

/// `n` links with random gaps between their ids.
fn random_links(rng: &mut Rng, n: u64) -> Vec<Link> {
    let mut id = u128::from(rng.below(50)) << 64;
    (0..n)
        .map(|_| {
            id += 1 + (u128::from(rng.below(3)) << 63);
            (id, rng.below(5000) as u32)
        })
        .collect()
}

fn write(dir: &TempDir, name: &str, links: &[Link]) -> LinkFile {
    let path = dir.path().join(name);
    LinkFile::write(path, 3, position(8), links.iter().map(|&l| Ok(l))).unwrap()
}

#[test]
fn a_file_is_scanned_from_any_id() {
    let dir = TempDir::new("links_scan");
    let mut rng = Rng::new(1);
    // Around the sizes of a page and of a read of several pages.
    for n in [0, 1, 199, 200, 201, 3200, 3201, 7000] {
        let links = random_links(&mut rng, n);
        let written = write(&dir, "a.links", &links);
        let file = LinkFile::open(written.path.clone()).unwrap();
        assert_eq!(file, written);
        assert_eq!((file.first, file.at), (3, position(8)));
        let mut from: Vec<u128> = vec![0, 1, u128::MAX];
        for _ in 0..40.min(n) {
            let (id, _) = links[rng.below(n) as usize];
            from.extend([id - 1, id, id + 1]);
        }
        for (i, from) in from.into_iter().enumerate() {
            let ahead = [1, 16, 3][i % 3];
            let found: Result<Vec<Link>, _> = file.scan(from, ahead).unwrap().collect();
            let at = links.partition_point(|l| l.0 < from);
            assert_eq!(found.unwrap(), links[at..], "{n} links, from {from}");
        }
    }
}

/// Links that several files and the memory hold come out in order, each once.
#[test]
fn files_and_memory_are_brought_together() {
    let dir = TempDir::new("links_merged");
    let mut rng = Rng::new(2);
    let all = random_links(&mut rng, 2000);
    let mut parts: Vec<Vec<Link>> = vec![Vec::new(); 4];
    for &link in &all {
        parts[rng.below(4) as usize].push(link);
        if rng.one_in(3) {
            parts[3].push(link);
        }
    }
    // Links with one id are the same allocation, so they are equal.
    parts[3].dedup();
    let files: Vec<LinkFile> = (parts[..3].iter().enumerate())
        .map(|(i, links)| write(&dir, &format!("{i}.links"), links))
        .collect();
    for from in [0, all[700].0, all[1999].0 + 1] {
        let merged = Merged::new(&files, &parts[3], from);
        let found: Result<Vec<Link>, _> = merged.collect();
        let at = all.partition_point(|l| l.0 < from);
        assert_eq!(found.unwrap(), all[at..]);
    }
    // A file made from them is the same as one made at once.
    let merged = Merged::new(&files, &parts[3], 0);
    let joined = LinkFile::write(dir.path().join("joined.links"), 3, position(8), merged).unwrap();
    let whole = write(&dir, "whole.links", &all);
    let read = |file: &LinkFile| std::fs::read(&file.path).unwrap();
    assert_eq!(read(&joined), read(&whole));
    let by_id: BTreeMap<u128, u32> = all.iter().copied().collect();
    assert_eq!(by_id.len(), all.len());
}

/// Every damaged byte and every cut is found, by the open or by the scan that reads it.
#[test]
fn damage_anywhere_is_found() {
    let dir = TempDir::new("links_damage");
    let links = random_links(&mut Rng::new(3), 250);
    let file = write(&dir, "a.links", &links);
    let whole = std::fs::read(&file.path).unwrap();
    let is_sound = || {
        let opened = LinkFile::open(file.path.clone());
        opened.is_ok_and(|f| f.scan(0, 2).unwrap().all(|link| link.is_ok()))
    };
    assert!(is_sound());
    for at in (0..whole.len()).step_by(7) {
        let mut bytes = whole.clone();
        bytes[at] ^= 0x10;
        std::fs::write(&file.path, &bytes).unwrap();
        assert!(!is_sound(), "byte {at}");
    }
    for len in [0, 50, 100, 4000, whole.len() - 1] {
        std::fs::write(&file.path, &whole[..len]).unwrap();
        assert!(!is_sound(), "cut at {len}");
    }
}
