//! Tests of the sealed block file: building it, reading it back and finding damage.

use super::*;
use crate::test_support::{Rng, TempDir};

fn build(dir: &TempDir, allocations: &[(u64, Vec<u8>)], chunk_size: usize) -> SealedBlock {
    let path = dir.path().join("block.sealed");
    let tmp = dir.path().join("block.tmp");
    let block = SealedBlock::build(&path, &tmp, 7, allocations, chunk_size, false).unwrap();
    assert!(!tmp.exists());
    block
}

fn sample(n: usize, most: u64, seed: u64) -> Vec<(u64, Vec<u8>)> {
    let mut rng = Rng::new(seed);
    (0..n)
        .map(|i| {
            let id = ((i as u64 % 3) << 32) | (i as u64 / 3);
            (id, rng.bytes_upto(most))
        })
        .collect::<std::collections::BTreeMap<_, _>>()
        .into_iter()
        .collect()
}

/// A file whose chunk table is damaged, with its file checksum made to match
/// again, still fails on its metadata checksum.
#[test]
fn the_metadata_checksum_covers_the_chunk_table() {
    let dir = TempDir::new("sealed_metadata");
    let allocations = sample(30, 40, 2);
    let block = build(&dir, &allocations, 128);
    let path = dir.path().join("block.sealed");
    let mut bytes = std::fs::read(&path).unwrap();
    assert_eq!(u16::from_le_bytes([bytes[4], bytes[5]]), 2);
    // A chunk's stored length, in the table.
    let footer = bytes.len() - FOOTER_LEN;
    let table = le_u64(&bytes, footer) as usize;
    bytes[table + 16] ^= 1;
    let n = bytes.len();
    let checksum = crc32c(&bytes[..n - 8]);
    bytes[n - 8..n - 4].copy_from_slice(&checksum.to_le_bytes());
    assert_eq!(parse(&bytes, 7), Err("fails its metadata checksum"));
    drop(block);
}

/// A file of another version is refused, by both ways of opening it, even with
/// both its checksums made to match.
#[test]
fn a_file_of_another_version_is_refused() {
    let dir = TempDir::new("sealed_other_version");
    build(&dir, &sample(30, 40, 3), 128);
    let path = dir.path().join("block.sealed");
    let mut bytes = std::fs::read(&path).unwrap();
    bytes[4..6].copy_from_slice(&1u16.to_le_bytes());
    let n = bytes.len();
    let footer = n - FOOTER_LEN;
    let dictionary = le_u64(&bytes, footer + 12) as usize;
    let metadata = metadata_checksum(
        &bytes[..HEADER_LEN],
        &bytes[dictionary..footer],
        &bytes[footer..],
    );
    bytes[footer + FOOTER_FIELDS..n - 8].copy_from_slice(&metadata.to_le_bytes());
    let checksum = crc32c(&bytes[..n - 8]);
    bytes[n - 8..n - 4].copy_from_slice(&checksum.to_le_bytes());
    assert_eq!(parse(&bytes, 7), Err("unknown version"));
    std::fs::write(&path, &bytes).unwrap();
    assert!(SealedBlock::open(&path, 7).is_err());
    assert!(SealedBlock::open_metadata(&path, 7).is_err());
}

/// Opening from the metadata alone finds what reading the whole file finds.
#[test]
fn the_metadata_alone_opens_what_the_whole_file_opens() {
    let dir = TempDir::new("sealed_metadata_open");
    let path = dir.path().join("block.sealed");
    for (n, allocations) in [sample(60, 50, 4), sample(1, 10, 5), Vec::new()]
        .into_iter()
        .enumerate()
    {
        build(&dir, &allocations, 128);
        let whole = SealedBlock::open(&path, 7).unwrap();
        let metadata = SealedBlock::open_metadata(&path, 7).unwrap();
        assert_eq!(metadata.rows, whole.rows, "set {n}");
        assert_eq!(
            (metadata.length, metadata.checksum, metadata.codec),
            (whole.length, whole.checksum, whole.codec),
            "set {n}"
        );
        for (id, bytes) in &allocations {
            assert_eq!(metadata.read_allocation(*id).unwrap().as_ref(), Some(bytes));
        }
        assert!(scrub(&path, 7, whole.length, whole.checksum).unwrap());
        assert!(!scrub(&path, 7, whole.length, whole.checksum ^ 1).unwrap());
        assert!(!scrub(&path, 8, whole.length, whole.checksum).unwrap());
    }
}

/// Damage to any byte outside the chunks is found from the metadata alone, except
/// in the file checksum, which only reading the whole file can check. Damage
/// inside a chunk is left to the scrub.
#[test]
fn the_metadata_alone_finds_damage_outside_the_chunks() {
    let dir = TempDir::new("sealed_metadata_damage");
    let allocations = sample(40, 40, 6);
    let block = build(&dir, &allocations, 128);
    let path = dir.path().join("block.sealed");
    let whole = std::fs::read(&path).unwrap();
    let (length, checksum) = (block.length, block.checksum);
    let chunks = HEADER_LEN
        ..block
            .rows
            .last()
            .map_or(HEADER_LEN, |r| (r.offset + u64::from(r.stored)) as usize);
    let file_checksum = whole.len() - 8..whole.len() - 4;
    for at in 0..whole.len() {
        let mut bytes = whole.clone();
        bytes[at] ^= 0x10;
        std::fs::write(&path, &bytes).unwrap();
        let opened = SealedBlock::open_metadata(&path, 7);
        if chunks.contains(&at) || file_checksum.contains(&at) {
            let opened = opened.unwrap_or_else(|e| panic!("byte {at}: {e}"));
            assert_eq!(opened.rows, block.rows, "byte {at}");
        } else {
            assert!(opened.is_err(), "byte {at}");
        }
        assert!(!scrub(&path, 7, length, checksum).unwrap(), "byte {at}");
    }
}

#[test]
fn every_allocation_reads_back() {
    let dir = TempDir::new("sealed_read_back");
    let allocations = sample(100, 60, 1);
    let block = build(&dir, &allocations, 128);
    assert!(block.rows.len() > 10);
    for (id, bytes) in &allocations {
        assert_eq!(block.read_allocation(*id).unwrap().as_ref(), Some(bytes));
    }
    assert_eq!(block.read_allocation(1 << 40).unwrap(), None);
    assert_eq!(block.read_allocation(0x2_0000_0100).unwrap(), None);

    // Reopening finds the same table and checksum.
    let again = SealedBlock::open(&dir.path().join("block.sealed"), 7).unwrap();
    assert_eq!(again.rows, block.rows);
    assert_eq!(
        (again.length, again.checksum),
        (block.length, block.checksum)
    );
    assert_eq!(again.length, std::fs::metadata(&again.path).unwrap().len());
}

#[test]
fn chunks_stay_near_their_size() {
    let dir = TempDir::new("sealed_chunks");
    let allocations = sample(200, 40, 2);
    let block = build(&dir, &allocations, 128);
    for (n, row) in block.rows.iter().enumerate() {
        let entries = block
            .unpack(*row, &block.read_chunk(*row).unwrap())
            .unwrap();
        assert!(row.raw as usize <= 128 || entries.len() == 1, "chunk {n}");
        // A chunk was closed only because the next allocation would not fit.
        if let Some(next) = block.rows.get(n + 1) {
            let next_len = block.read_allocation(next.first).unwrap().unwrap().len();
            assert!(row.raw as usize + 12 + next_len > 128, "chunk {n}");
        }
    }
}

#[test]
fn chunk_boundaries() {
    let dir = TempDir::new("sealed_boundaries");
    // A large allocation between small ones gets a chunk to itself.
    let allocations = vec![(1, vec![1; 10]), (2, vec![2; 500]), (3, vec![3; 10])];
    let block = build(&dir, &allocations, 128);
    assert_eq!(block.rows.len(), 3);
    for (id, bytes) in &allocations {
        assert_eq!(block.read_allocation(*id).unwrap().as_ref(), Some(bytes));
    }

    let one = vec![(5u64 << 32, b"only".to_vec())];
    let block = build(&dir, &one, 128);
    assert_eq!(block.rows.len(), 1);
    assert_eq!(
        block.read_allocation(5 << 32).unwrap(),
        Some(b"only".to_vec())
    );

    let block = build(&dir, &[], 128);
    assert!(block.rows.is_empty());
    assert_eq!(block.read_allocation(0).unwrap(), None);
    let again = SealedBlock::open(&dir.path().join("block.sealed"), 7).unwrap();
    assert!(again.rows.is_empty());
}

#[test]
fn damage_is_detected() {
    let dir = TempDir::new("sealed_damage");
    let allocations = sample(30, 40, 3);
    let block = build(&dir, &allocations, 128);
    let path = dir.path().join("block.sealed");
    let whole = std::fs::read(&path).unwrap();

    // A damaged chunk fails when read, and fails the whole-file check.
    let mut bytes = whole.clone();
    let row = block.rows[1];
    bytes[row.offset as usize + 5] ^= 1;
    std::fs::write(&path, &bytes).unwrap();
    let first_in_row = row.first;
    assert!(block.read_allocation(first_in_row).is_err());
    assert!(
        block
            .read_allocation(block.rows[0].first)
            .unwrap()
            .is_some()
    );
    assert_eq!(
        SealedBlock::open(&path, 7).unwrap_err().kind(),
        io::ErrorKind::InvalidData
    );

    // Every byte of the footer is covered.
    for at in whole.len() - FOOTER_LEN..whole.len() {
        let mut bytes = whole.clone();
        bytes[at] ^= 0x10;
        std::fs::write(&path, &bytes).unwrap();
        assert!(SealedBlock::open(&path, 7).is_err(), "byte {at}");
    }
    // A cut file, and another block's file.
    std::fs::write(&path, &whole[..whole.len() - 1]).unwrap();
    assert!(SealedBlock::open(&path, 7).is_err());
    std::fs::write(&path, &whole).unwrap();
    assert!(SealedBlock::open(&path, 8).is_err());
    assert!(SealedBlock::open(&path, 7).is_ok());
}

/// Random files rewritten with random ids of theirs: the new file is the one that a build
/// of only those allocations writes, byte for byte.
#[test]
fn a_rewrite_writes_the_file_a_build_of_what_is_kept_would() {
    use crate::wire::runs::runs_from_ids;
    let dir = TempDir::new("sealed_rewrite");
    let at = |name: &str| dir.path().join(name);
    for seed in 0..40 {
        let mut rng = Rng::new(seed);
        let all = sample(1 + rng.below(60) as usize, 90, seed);
        let block = build(&dir, &all, 128);
        let odds = 1 + rng.below(4);
        let mut kept = all.clone();
        kept.retain(|_| rng.one_in(odds));
        if kept.is_empty() {
            kept.push(all[0].clone());
        }
        let keep = runs_from_ids(kept.iter().map(|(id, _)| *id));
        let version = (block.length(), block.checksum());
        let from = at("block.sealed");
        let run = |keep: &[Run], version| {
            rewrite(&from, &at("new"), 7, version, keep, 128, false).unwrap()
        };
        let Rewrite::Written(written) = run(&keep, version) else {
            panic!("seed {seed}");
        };
        assert_eq!(written, write(&at("built"), 7, &kept, 128, false).unwrap());
        assert_eq!(
            std::fs::read(at("new")).unwrap(),
            std::fs::read(at("built")).unwrap()
        );

        // Ids that the file does not hold are named, and nothing is written.
        std::fs::remove_file(at("new")).unwrap();
        let absent = [(1 << 32) | 1000, (9 << 32) | 1, (9 << 32) | 2];
        let mut ids: Vec<u64> = kept.iter().map(|(id, _)| *id).chain(absent).collect();
        ids.sort_unstable();
        match run(&runs_from_ids(ids), version) {
            Rewrite::Missing(ids) => assert_eq!(ids, absent, "seed {seed}"),
            other => panic!("seed {seed}: {other:?}"),
        }
        let another = (version.0, version.1 ^ 1);
        assert!(matches!(run(&keep, another), Rewrite::Damaged));
        assert!(!at("new").exists());
    }
}
