//! Record handles, against a model of a record that acts as a file does.

use std::io;
use std::io::{BufRead, BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::time::Duration;

use super::support::{PLAIN, cluster, get, partition, put_all, rk, settings};
use crate::engine::*;
use crate::test_support::{Rng, SimCluster, SimConnector, sim_client_config};

/// A record as a file holds it, with a position.
#[derive(Debug, Default)]
struct FileModel {
    bytes: Vec<u8>,
    position: u64,
}

impl FileModel {
    fn len(&self) -> u64 {
        self.bytes.len() as u64
    }

    /// Fills a gap between the end and the position with zeros.
    fn reach(&mut self) {
        if self.position > self.len() {
            self.bytes.resize(self.position as usize, 0);
        }
    }

    fn write(&mut self, data: &[u8]) {
        if data.is_empty() {
            return;
        }
        self.reach();
        let at = self.position as usize;
        let end = (at + data.len()).min(self.bytes.len());
        self.bytes.splice(at..end, data.iter().copied());
        self.position += data.len() as u64;
    }

    fn read(&mut self, n: usize) -> Vec<u8> {
        let at = (self.position as usize).min(self.bytes.len());
        let end = (at + n).min(self.bytes.len());
        self.position += (end - at) as u64;
        self.bytes[at..end].to_vec()
    }

    fn seek(&mut self, from: SeekFrom) -> Option<u64> {
        let target = match from {
            SeekFrom::Start(n) => Some(n),
            SeekFrom::End(d) => self.len().checked_add_signed(d),
            SeekFrom::Current(d) => self.position.checked_add_signed(d),
        }?;
        self.position = target;
        Some(target)
    }

    fn insert(&mut self, data: &[u8]) {
        if data.is_empty() {
            return;
        }
        self.reach();
        let at = self.position as usize;
        self.bytes.splice(at..at, data.iter().copied());
        self.position += data.len() as u64;
    }

    /// False if the bytes are not all in the record.
    fn delete(&mut self, n: u64) -> bool {
        if n == 0 {
            return true;
        }
        if self.position + n > self.len() {
            return false;
        }
        let at = self.position as usize;
        self.bytes.drain(at..at + n as usize);
        true
    }

    fn truncate(&mut self, len: u64) {
        self.bytes.resize(len as usize, 0);
    }

    /// Adds at the end and moves there; adding nothing moves nothing.
    fn append(&mut self, data: &[u8]) {
        if data.is_empty() {
            return;
        }
        self.bytes.extend_from_slice(data);
        self.position = self.len();
    }
}

fn handles_cluster(name: &str, write_buffer: usize) -> (SimCluster, Engine<SimConnector>) {
    let c = cluster(name);
    let engine = c.engine(Settings {
        write_buffer,
        ..settings()
    });
    (c, engine)
}

#[test]
fn read_write_and_seek_against_a_model() {
    for (n, write_buffer) in [0, 5, 64].into_iter().enumerate() {
        let (_c, engine) = handles_cluster(&format!("magoi_handles_{n}"), write_buffer);
        let db = partition(&engine, "db", PLAIN);
        let mut rng = Rng::new(11 + n as u64);
        let first = rng.bytes(70);
        put_all(&db, &[(1, &first)]);
        let mut model = FileModel {
            bytes: first,
            position: 0,
        };
        let mut tx = db.begin().unwrap();
        let mut handle = tx.record_mut(rk(1)).unwrap();
        for step in 0..300 {
            let context = format!("buffer {write_buffer} step {step}");
            let len = model.len();
            match rng.below(13) {
                0..=3 => {
                    let data = rng.bytes_upto(12);
                    handle.write_all(&data).unwrap();
                    model.write(&data);
                }
                4 | 5 => {
                    let want = model.read(rng.upto(20) as usize);
                    let mut got = vec![0; want.len()];
                    handle.read_exact(&mut got).unwrap();
                    assert_eq!(got, want, "{context}");
                }
                6 => {
                    let from = match rng.below(3) {
                        0 => SeekFrom::Start(rng.upto(len + 20)),
                        1 => SeekFrom::End(rng.upto(len + 30) as i64 - len as i64 - 10),
                        _ => SeekFrom::Current(rng.upto(40) as i64 - 20),
                    };
                    let want = model.seek(from);
                    let got = handle.seek(from);
                    match (want, got) {
                        (Some(want), Ok(got)) => assert_eq!(got, want, "{context}"),
                        (None, Err(err)) => {
                            assert_eq!(err.kind(), io::ErrorKind::InvalidInput, "{context}");
                        }
                        other => panic!("{other:?}: {context}"),
                    }
                }
                7 => {
                    let data = rng.bytes_upto(6);
                    handle.insert(&data).unwrap();
                    model.insert(&data);
                }
                8 => {
                    // What fits: a delete past the end would fail the commit
                    // (`every_failed_edit_fails_the_commit`).
                    let room = len.saturating_sub(model.position);
                    let n = rng.upto(room.min(8));
                    assert!(model.delete(n), "{context}");
                    handle.delete(n).unwrap();
                }
                9 => {
                    let n = rng.upto(20);
                    handle.insert_zeros(n).unwrap();
                    model.insert(&vec![0; n as usize]);
                }
                10 => {
                    let to = rng.upto(len + 15);
                    handle.truncate(to).unwrap();
                    model.truncate(to);
                }
                11 => {
                    let data = rng.bytes_upto(12);
                    handle.append(&data).unwrap();
                    model.append(&data);
                }
                _ => handle.flush().unwrap(),
            }
            assert_eq!(handle.len(), model.len(), "{context}");
            assert_eq!(
                handle.stream_position().unwrap(),
                model.position,
                "{context}"
            );
        }
        handle.finish().unwrap();
        assert_eq!(tx.get(rk(1)).unwrap(), model.bytes, "buffer {write_buffer}");
        tx.commit().unwrap();
        assert_eq!(get(&db, 1), model.bytes, "buffer {write_buffer}");
    }
}

#[test]
fn buf_reader_buf_writer_and_io_copy() {
    let (_c, engine) = handles_cluster("magoi_bufread", 64);
    let db = partition(&engine, "db", PLAIN);
    let mut bytes = b"line one\nline two\n".to_vec();
    bytes.extend(Rng::new(3).bytes(500));
    put_all(&db, &[(1, &bytes)]);

    let mut tx = db.begin().unwrap();
    let mut lines = BufReader::new(tx.record(rk(1)).unwrap());
    let mut line = String::new();
    lines.read_line(&mut line).unwrap();
    assert_eq!(line, "line one\n");
    line.clear();
    lines.read_line(&mut line).unwrap();
    assert_eq!(line, "line two\n");
    drop(lines);

    let mut copied = Vec::new();
    io::copy(&mut tx.record(rk(1)).unwrap(), &mut copied).unwrap();
    assert_eq!(copied, bytes);
    let mut all = Vec::new();
    tx.record(rk(1)).unwrap().read_to_end(&mut all).unwrap();
    assert_eq!(all, bytes);

    // Into a record, through `io::copy` and through a `BufWriter`.
    let mut handle = tx.record_mut(rk(2)).unwrap();
    io::copy(&mut &bytes[..], &mut handle).unwrap();
    handle.finish().unwrap();
    let mut writer = BufWriter::new(tx.record_mut(rk(3)).unwrap());
    for i in 0..20 {
        writeln!(writer, "row {i}").unwrap();
    }
    writer.into_inner().unwrap().finish().unwrap();
    tx.commit().unwrap();
    assert_eq!(get(&db, 2), bytes);
    let rows: String = (0..20).map(|i| format!("row {i}\n")).collect();
    assert_eq!(get(&db, 3), rows.as_bytes());
}

#[test]
fn the_write_buffer_applies_runs_in_order_with_edits_by_method() {
    let (_c, engine) = handles_cluster("magoi_runs", 64);
    let db = partition(&engine, "db", PLAIN);
    let mut tx = db.begin().unwrap();
    let mut handle = tx.record_mut(rk(1)).unwrap();
    handle.write_all(b"hello").unwrap();
    assert_eq!(handle.edits, 0);
    // The run is applied before the insert, which goes after it.
    handle.insert(b"X").unwrap();
    assert_eq!(handle.edits, 2);
    handle.seek(SeekFrom::Start(0)).unwrap();
    handle.write_all(b"J").unwrap();
    // Applied before the delete, which removes the byte after it.
    handle.delete(1).unwrap();
    assert_eq!(handle.edits, 4);
    // And before a read.
    handle.seek(SeekFrom::End(0)).unwrap();
    handle.write_all(b"!").unwrap();
    handle.seek(SeekFrom::Start(0)).unwrap();
    let mut all = Vec::new();
    handle.read_to_end(&mut all).unwrap();
    assert_eq!(all, b"JlloX!");
    handle.finish().unwrap();
    assert_eq!(tx.get(rk(1)).unwrap(), b"JlloX!");
}

#[test]
fn a_seek_between_two_writes_that_continue_each_other_keeps_one_run() {
    let (_c, engine) = handles_cluster("magoi_one_run", 64);
    let db = partition(&engine, "db", PLAIN);
    let mut tx = db.begin().unwrap();
    let mut handle = tx.record_mut(rk(1)).unwrap();
    handle.write_all(b"ab").unwrap();
    assert_eq!(handle.stream_position().unwrap(), 2);
    handle.write_all(b"cd").unwrap();
    // The length counts the gathered bytes, and seeking away and back is free.
    assert_eq!(handle.seek(SeekFrom::End(0)).unwrap(), 4);
    handle.seek(SeekFrom::Start(0)).unwrap();
    handle.seek(SeekFrom::Start(4)).unwrap();
    handle.write_all(b"ef").unwrap();
    assert_eq!(handle.edits, 0);
    handle.flush().unwrap();
    assert_eq!(handle.edits, 1);

    // Past the end, an empty write does nothing, and a write opens a hole first.
    handle.seek(SeekFrom::Start(100)).unwrap();
    handle.write_all(&[]).unwrap();
    assert_eq!(handle.len(), 6);
    handle.seek(SeekFrom::Start(10)).unwrap();
    handle.write_all(b"z").unwrap();
    assert_eq!(handle.len(), 11);
    handle.finish().unwrap();
    assert_eq!(tx.get(rk(1)).unwrap(), b"abcdef\0\0\0\0z");
}

#[test]
fn seeks_before_the_start_fail_and_reads_past_the_end_return_nothing() {
    let (_c, engine) = handles_cluster("magoi_seeks", 64);
    let db = partition(&engine, "db", PLAIN);
    put_all(&db, &[(1, b"abc")]);
    let tx = db.begin().unwrap();
    let mut record = tx.record(rk(1)).unwrap();
    assert_eq!(record.len(), 3);
    record.seek(SeekFrom::Start(2)).unwrap();
    for from in [SeekFrom::Current(-3), SeekFrom::End(-4)] {
        let err = record.seek(from).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        assert_eq!(record.stream_position().unwrap(), 2);
    }
    record.seek(SeekFrom::Start(10)).unwrap();
    assert_eq!(record.read(&mut [0; 4]).unwrap(), 0);
    // A missing record reads as empty.
    let mut missing = tx.record(rk(2)).unwrap();
    assert!(missing.is_empty());
    assert_eq!(missing.read(&mut [0; 4]).unwrap(), 0);
}

#[test]
fn a_record_cut_to_nothing_is_gone_and_a_system_key_opens_for_writing() {
    let (_c, engine) = handles_cluster("magoi_cut", 64);
    let db = partition(&engine, "db", PLAIN);
    put_all(&db, &[(1, b"abc")]);
    let mut tx = db.begin().unwrap();
    let mut handle = tx.record_mut(rk(1)).unwrap();
    handle.truncate(0).unwrap();
    handle.finish().unwrap();
    assert_eq!(tx.len(rk(1)).unwrap(), 0);
    // The tree transaction knows no system key: the last key opens for writing.
    let last = rk(u128::MAX);
    let mut handle = tx.record_mut(last).unwrap();
    handle.write_all(b"mine").unwrap();
    handle.finish().unwrap();
    tx.commit().unwrap();
    assert_eq!(get(&db, 1), b"");
    assert_eq!(db.view().unwrap().get(last).unwrap(), b"mine");
}

#[test]
fn a_handle_that_only_reads_notes_nothing() {
    let (_c, engine) = handles_cluster("magoi_reader", 64);
    let db = partition(&engine, "db", PLAIN);
    put_all(&db, &[(1, b"abc")]);
    let mut tx = db.begin().unwrap();
    let mut handle = tx.record_mut(rk(1)).unwrap();
    let mut all = Vec::new();
    handle.read_to_end(&mut all).unwrap();
    handle.seek(SeekFrom::Start(1)).unwrap();
    handle.finish().unwrap();
    assert_eq!(all, b"abc");
    assert_eq!(tx.edits().count(), 0);
    assert!(!tx.has_pending());
}

/// A transaction whose block client has never read the leaves of record 1: the
/// record is written through another set, and neighbour reads are off.
fn tx_on_a_cold_record(db: &Partition<SimConnector>) -> Tx<SimConnector> {
    put_all(db, &[(1, &[7; 100])]);
    // Holds the set that wrote the record, so the next transaction gets a new one.
    let holder = db.begin().unwrap();
    let tx = db.begin().unwrap();
    assert_ne!(
        tx.partition_client_address(),
        holder.partition_client_address()
    );
    tx
}

fn stop_block_servers(c: &SimCluster) {
    for i in 0..3 {
        c.stop_server(i);
    }
}

fn cold_cluster(name: &str) -> (SimCluster, Engine<SimConnector>) {
    cold_cluster_with(name, |_| {})
}

/// [`cold_cluster`], with other settings changed by `change`.
fn cold_cluster_with(
    name: &str,
    change: impl FnOnce(&mut Settings),
) -> (SimCluster, Engine<SimConnector>) {
    let c = cluster(name);
    let mut settings = Settings {
        block_client: ClientConfig {
            neighbours: false,
            ..sim_client_config()
        },
        ..settings()
    };
    change(&mut settings);
    let engine = c.engine(settings);
    (c, engine)
}

fn start_block_servers(c: &SimCluster) {
    for i in 0..3 {
        c.start_server(i);
    }
    c.network.run_for(Duration::from_secs(1));
}

#[test]
fn a_dropped_handles_failure_is_returned_by_commit() {
    let (c, engine) = cold_cluster("magoi_dropped_handle");
    let db = partition(&engine, "db", PLAIN);
    let mut tx = tx_on_a_cold_record(&db);
    // Opening reads branches only.
    let mut handle = tx.record_mut(rk(1)).unwrap();
    stop_block_servers(&c);
    handle.seek(SeekFrom::Start(40)).unwrap();
    handle.write_all(b"new").unwrap();
    // Applying the run reads the leaf it overwrites, which no server can give.
    drop(handle);
    assert!(matches!(tx.error, Some(Error::Tree(_))));
    // With the servers back, a flush would work: the error is the handle's.
    for i in 0..3 {
        c.start_server(i);
    }
    c.network.run_for(Duration::from_secs(1));
    assert!(matches!(tx.commit(), Err(Error::Tree(_))));
}

#[test]
fn finish_reports_a_failure_itself() {
    let (c, engine) = cold_cluster("magoi_finish_fails");
    let db = partition(&engine, "db", PLAIN);
    let mut tx = tx_on_a_cold_record(&db);
    let base = tx.base();
    let mut handle = tx.record_mut(rk(1)).unwrap();
    stop_block_servers(&c);
    handle.seek(SeekFrom::Start(40)).unwrap();
    handle.write_all(b"new").unwrap();
    assert!(matches!(handle.finish(), Err(Error::Tree(_))));
    // The commit returns it again, and sends nothing.
    start_block_servers(&c);
    assert!(matches!(tx.commit(), Err(Error::Tree(_))));
    assert_eq!(db.head().unwrap(), base);
}

/// The edits by method that need a leaf of record 1 that no server can give: each
/// fails, and leaves the record, the handle's length and its position as they were.
#[test]
fn failed_edits_by_method_leave_the_handle_as_it_was() {
    type Edit = fn(&mut RecordMut<'_, SimConnector>) -> Result<(), Error>;
    let edits: [(&str, Edit); 5] = [
        ("insert", |h| h.insert(b"new")),
        ("delete", |h| h.delete(5)),
        ("insert_zeros", |h| h.insert_zeros(5)),
        ("truncate", |h| h.truncate(40)),
        ("write", |h| Ok(h.write_all(&[1; 64])?)),
    ];
    for (name, edit) in edits {
        let (c, engine) = cold_cluster(&format!("magoi_failed_{name}"));
        let db = partition(&engine, "db", PLAIN);
        let mut tx = tx_on_a_cold_record(&db);
        let mut handle = tx.record_mut(rk(1)).unwrap();
        handle.seek(SeekFrom::Start(40)).unwrap();
        stop_block_servers(&c);
        assert!(matches!(edit(&mut handle), Err(Error::Tree(_))), "{name}");
        assert_eq!(handle.len(), 100, "{name}");
        assert_eq!(handle.stream_position().unwrap(), 40, "{name}");
        start_block_servers(&c);
        // Reads and searches through the handle see the record as it was.
        let mut all = Vec::new();
        handle.read_to_end(&mut all).unwrap();
        assert_eq!(all, [7; 60], "{name}");
        assert_eq!(handle.seek_data(0).unwrap(), Some(0), "{name}");
        assert_eq!(handle.seek_hole(0).unwrap(), Some(100), "{name}");
        handle.finish().unwrap();
        assert_eq!(tx.get(rk(1)).unwrap(), [7; 100], "{name}");
    }
}

/// An insert larger than a quarter of the tree's budget is applied in pieces, and the
/// pieces before a failed one stay: the handle reads the length again, so it agrees
/// with the tree, and a later delete works.
#[test]
fn a_failed_insert_in_pieces_leaves_the_length_the_tree_has() {
    for large_write in [false, true] {
        let (c, engine) = cold_cluster_with(&format!("magoi_pieces_{large_write}"), |s| {
            s.tree_memory_budget = 64;
        });
        let db = partition(&engine, "db", PLAIN);
        let mut tx = db.begin().unwrap();
        let mut handle = tx.record_mut(rk(1)).unwrap();
        stop_block_servers(&c);
        let result = if large_write {
            // A write as large as the buffer goes straight to the tree's `write`.
            handle.write_all(&[7; 2000]).map_err(Error::from)
        } else {
            handle.insert(&[7; 2000])
        };
        assert!(matches!(result, Err(Error::Tree(_))), "{result:?}");
        let len = handle.len();
        assert!(len > 0 && len < 2000, "{len}");
        start_block_servers(&c);
        assert_eq!(handle.seek(SeekFrom::End(0)).unwrap(), len);
        handle.seek(SeekFrom::Start(0)).unwrap();
        let mut all = Vec::new();
        handle.read_to_end(&mut all).unwrap();
        assert_eq!(all, vec![7; len as usize]);
        handle.seek(SeekFrom::Start(0)).unwrap();
        handle.delete(10).unwrap();
        assert_eq!(handle.len(), len - 10);
        handle.finish().unwrap();
        assert_eq!(tx.len(rk(1)).unwrap(), len - 10);
        // The pieces the failed insert left are never committed.
        assert!(matches!(tx.commit(), Err(Error::Tree(_))));
        assert_eq!(get(&db, 1), b"");
    }
}

/// Every edit that fails, through the transaction or a handle, fails the commit, which
/// returns the first such error and sends nothing (the user's decision of 24 November
/// 2026): a refusal that changed nothing, such as an edit past the end, as much as a
/// failure part way, and one no caller saw, such as a `BufWriter`'s dropped unflushed.
/// A read that fails, and a seek refused, do not.
#[test]
fn every_failed_edit_fails_the_commit() {
    type Fail = fn(&mut Tx<SimConnector>) -> Result<(), Error>;
    // Refused with the servers up, by the tree or by the handle.
    let refusals: [(&str, Fail); 6] = [
        ("insert", |tx| tx.insert(rk(1), 101, b"x")),
        ("delete", |tx| tx.delete(rk(1), 99, 2)),
        ("overwrite", |tx| tx.overwrite(rk(1), 99, b"xy")),
        ("handle delete", |tx| {
            let mut handle = tx.record_mut(rk(1))?;
            handle.seek(SeekFrom::Start(99))?;
            handle.delete(2)
        }),
        ("handle insert_zeros", |tx| {
            tx.record_mut(rk(1))?.insert_zeros(u64::MAX)
        }),
        ("handle truncate", |tx| {
            tx.record_mut(rk(1))?.truncate(u64::MAX)
        }),
    ];
    let c = cluster("magoi_failed_edit_refusals");
    let engine = c.engine(settings());
    let db = partition(&engine, "db", PLAIN);
    put_all(&db, &[(1, &[7; 100])]);
    let head = db.head().unwrap();
    for (name, fail) in refusals {
        let mut tx = db.begin().unwrap();
        tx.put(rk(2), b"before").unwrap();
        assert!(matches!(fail(&mut tx), Err(Error::Tree(_))), "{name}");
        // Reads and edits still run.
        tx.put(rk(3), b"after").unwrap();
        assert_eq!(tx.get(rk(3)).unwrap(), b"after");
        let err = tx.commit().unwrap_err();
        let want_too_large = name.ends_with("insert_zeros") || name.ends_with("truncate");
        match err {
            Error::Tree(BTreeError::TooLarge) => assert!(want_too_large, "{name}"),
            Error::Tree(BTreeError::OutOfBounds { .. }) => assert!(!want_too_large, "{name}"),
            other => panic!("{name}: {other:?}"),
        }
        assert_eq!(db.head().unwrap(), head, "{name}");
    }
    // The first failure is the one returned.
    let mut tx = db.begin().unwrap();
    assert!(tx.delete(rk(1), 99, 2).is_err());
    assert!(
        tx.record_mut(rk(1))
            .unwrap()
            .insert_zeros(u64::MAX)
            .is_err()
    );
    assert!(matches!(
        tx.commit(),
        Err(Error::Tree(BTreeError::OutOfBounds { .. }))
    ));
    // Reads that fail and seeks refused leave the transaction to commit.
    let mut tx = db.begin().unwrap();
    let mut handle = tx.record_mut(rk(1)).unwrap();
    assert!(handle.seek(SeekFrom::Current(-1)).is_err());
    handle.finish().unwrap();
    tx.put(rk(2), b"kept").unwrap();
    tx.commit().unwrap();
    assert_eq!(get(&db, 2), b"kept");

    // Failed with the block servers stopped, once a handle is open (opening reads, and
    // a failed read is not an edit): each reads a leaf no server can give.
    type Cold = fn(&mut Tx<SimConnector>, &SimCluster) -> Result<(), Error>;
    let failures: [(&str, Cold, bool); 12] = [
        (
            "tx put",
            |tx, c| {
                stop_block_servers(c);
                tx.put(rk(1), b"x")
            },
            true,
        ),
        (
            "tx remove",
            |tx, c| {
                stop_block_servers(c);
                tx.remove(rk(1))
            },
            true,
        ),
        (
            "tx compact",
            |tx, c| {
                stop_block_servers(c);
                tx.compact(rk(1)).map(|_| ())
            },
            true,
        ),
        (
            "handle append",
            |tx, c| {
                let mut handle = tx.record_mut(rk(1))?;
                stop_block_servers(c);
                // As large as the 64-byte buffer, so applied at once.
                handle.append(&[1; 64])
            },
            true,
        ),
        (
            "handle insert",
            |tx, c| {
                let mut handle = tx.record_mut(rk(1))?;
                stop_block_servers(c);
                handle.seek(SeekFrom::Start(40))?;
                handle.insert(b"x")
            },
            true,
        ),
        (
            "handle truncate, cutting",
            |tx, c| {
                let mut handle = tx.record_mut(rk(1))?;
                stop_block_servers(c);
                handle.truncate(40)
            },
            true,
        ),
        (
            "tx insert",
            |tx, c| {
                stop_block_servers(c);
                tx.insert(rk(1), 40, b"x")
            },
            true,
        ),
        (
            "tx append",
            |tx, c| {
                stop_block_servers(c);
                tx.append(rk(4), b"x")
            },
            true,
        ),
        (
            "handle write, flushed",
            |tx, c| {
                let mut handle = tx.record_mut(rk(1))?;
                stop_block_servers(c);
                handle.seek(SeekFrom::Start(40))?;
                handle.write_all(b"new")?;
                Ok(handle.flush()?)
            },
            true,
        ),
        (
            "handle write that fills the buffer, its error handled",
            |tx, c| {
                let mut handle = tx.record_mut(rk(1))?;
                stop_block_servers(c);
                handle.seek(SeekFrom::Start(40))?;
                // Gathered, then filled to the 64-byte buffer by the next write, whose
                // apply fails; the caller handles the error and ends the handle.
                assert_eq!(handle.write(&[1; 10])?, 10);
                assert!(handle.write(&[1; 60]).is_err());
                handle.finish()
            },
            false,
        ),
        (
            "appender in a BufWriter dropped unflushed",
            |tx, c| {
                // The `BufWriter`'s flush on drop hands the appender 100 bytes, applied at
                // once and failing; the `BufWriter` drops the error.
                let mut writer = BufWriter::with_capacity(200, tx.appender(rk(1))?);
                stop_block_servers(c);
                writer.write_all(&[2; 100])?;
                drop(writer);
                Ok(())
            },
            false,
        ),
        (
            "dropped handle",
            |tx, c| {
                let mut handle = tx.record_mut(rk(1))?;
                stop_block_servers(c);
                handle.seek(SeekFrom::Start(40))?;
                handle.write_all(b"new")?;
                drop(handle);
                Ok(())
            },
            false,
        ),
    ];
    for (name, fail, reported) in failures {
        let (c, engine) = cold_cluster_with(&format!("magoi_failed_edit_{reported}_{name}"), |s| {
            s.block_client.cache_budget = 0;
            s.write_buffer = 64;
        });
        let db = partition(&engine, "db", PLAIN);
        let mut tx = tx_on_a_cold_record(&db);
        let base = tx.base();
        let result = fail(&mut tx, &c);
        assert_eq!(result.is_err(), reported, "{name}: {result:?}");
        assert!(matches!(tx.error, Some(Error::Tree(_))), "{name}");
        // With the servers back, a flush would work: the edit's failure stays.
        start_block_servers(&c);
        tx.put(rk(2), b"after").unwrap();
        assert!(matches!(tx.commit(), Err(Error::Tree(_))), "{name}");
        assert_eq!(db.head().unwrap(), base, "{name}");
        assert_eq!(get(&db, 1), [7; 100], "{name}");
    }
    // A read that fails is not an edit: through the transaction, through a handle, or
    // in opening one.
    let (c, engine) = cold_cluster_with("magoi_failed_read", |s| s.block_client.cache_budget = 0);
    let db = partition(&engine, "db", PLAIN);
    let mut tx = tx_on_a_cold_record(&db);
    let mut handle = tx.record_mut(rk(1)).unwrap();
    stop_block_servers(&c);
    let mut buf = [0; 10];
    assert!(handle.read(&mut buf).is_err());
    handle.finish().unwrap();
    assert!(tx.get(rk(1)).is_err());
    assert!(tx.record_mut(rk(1)).is_err());
    assert!(tx.error.is_none());
    start_block_servers(&c);
    tx.put(rk(2), b"after").unwrap();
    tx.commit().unwrap();
    assert_eq!(get(&db, 2), b"after");
}

/// With no cache, a failed edit cannot read the length again either: the handle reads
/// it at its next operation.
#[test]
fn a_length_that_cannot_be_read_again_is_read_at_the_next_operation() {
    let (c, engine) = cold_cluster_with("magoi_stale_length", |s| s.block_client.cache_budget = 0);
    let db = partition(&engine, "db", PLAIN);
    let mut tx = tx_on_a_cold_record(&db);
    let mut handle = tx.record_mut(rk(1)).unwrap();
    handle.seek(SeekFrom::Start(40)).unwrap();
    stop_block_servers(&c);
    assert!(handle.delete(5).is_err());
    assert!(handle.stale);
    start_block_servers(&c);
    assert_eq!(handle.seek(SeekFrom::End(0)).unwrap(), 100);
    assert!(!handle.stale);
    handle.seek(SeekFrom::Start(40)).unwrap();
    let mut all = Vec::new();
    handle.read_to_end(&mut all).unwrap();
    assert_eq!(all, [7; 60]);
    handle.seek(SeekFrom::Start(40)).unwrap();
    handle.delete(5).unwrap();
    handle.finish().unwrap();
    assert_eq!(tx.len(rk(1)).unwrap(), 95);
}

/// A gathered run that fails to apply is dropped, and the position goes back to where
/// it started, whether the apply came from a full buffer or from `flush`.
#[test]
fn a_dropped_run_takes_the_position_back_to_its_start() {
    for by_flush in [false, true] {
        let (c, engine) = cold_cluster(&format!("magoi_dropped_run_{by_flush}"));
        let db = partition(&engine, "db", PLAIN);
        let mut tx = tx_on_a_cold_record(&db);
        let mut handle = tx.record_mut(rk(1)).unwrap();
        handle.seek(SeekFrom::Start(40)).unwrap();
        stop_block_servers(&c);
        // Gathered, so it succeeds for now.
        handle.write_all(&[1; 10]).unwrap();
        assert_eq!(handle.stream_position().unwrap(), 50);
        let err = if by_flush {
            handle.flush().unwrap_err()
        } else {
            // Fills the 64-byte buffer, whose apply fails.
            handle.write(&[2; 60]).unwrap_err()
        };
        assert!(matches!(Error::from(err), Error::Tree(_)));
        assert_eq!(handle.stream_position().unwrap(), 40, "flush {by_flush}");
        assert_eq!(handle.len(), 100, "flush {by_flush}");
        start_block_servers(&c);
        let mut all = Vec::new();
        handle.read_to_end(&mut all).unwrap();
        assert_eq!(all, [7; 60], "flush {by_flush}");
        handle.finish().unwrap();
        assert_eq!(tx.get(rk(1)).unwrap(), [7; 100]);
    }
}

/// An append that fails, gathered or applied as it comes, leaves the record and the
/// handle's length as they were. The position of a gathered one goes back to where its
/// bytes would have started, the record's end; one applied as it comes never moved it.
/// A dropped appender's failure is returned by `commit`.
#[test]
fn a_failed_append_leaves_the_handle_as_it_was() {
    for gathered in [false, true] {
        let name = format!("magoi_failed_append_{gathered}");
        let (c, engine) = cold_cluster_with(&name, |s| s.block_client.cache_budget = 0);
        let db = partition(&engine, "db", PLAIN);
        let mut tx = tx_on_a_cold_record(&db);
        let mut handle = tx.record_mut(rk(1)).unwrap();
        handle.seek(SeekFrom::Start(40)).unwrap();
        stop_block_servers(&c);
        let result = if gathered {
            handle.append(&[1; 10]).unwrap();
            assert_eq!(handle.len(), 110);
            assert_eq!(handle.stream_position().unwrap(), 110);
            handle.flush().map_err(Error::from)
        } else {
            // As large as the 64-byte buffer, so applied at once.
            handle.append(&[1; 64])
        };
        assert!(matches!(result, Err(Error::Tree(_))), "{result:?}");
        assert_eq!(handle.len(), 100, "gathered {gathered}");
        let position = if gathered { 100 } else { 40 };
        assert_eq!(handle.stream_position().unwrap(), position);
        start_block_servers(&c);
        handle.finish().unwrap();
        assert_eq!(tx.get(rk(1)).unwrap(), [7; 100], "gathered {gathered}");
    }

    let (c, engine) = cold_cluster_with("magoi_dropped_appender", |s| {
        s.block_client.cache_budget = 0
    });
    let db = partition(&engine, "db", PLAIN);
    let mut tx = tx_on_a_cold_record(&db);
    let mut appender = tx.appender(rk(1)).unwrap();
    stop_block_servers(&c);
    appender.write_all(b"late").unwrap();
    drop(appender);
    assert!(matches!(tx.error, Some(Error::Tree(_))));
    start_block_servers(&c);
    assert!(matches!(tx.commit(), Err(Error::Tree(_))));
}

/// An append or a compaction that fails is still noted, as what it would have been,
/// since it can fail part way and leave some of its changes. An append is noted before
/// it runs. A compaction is noted after it runs, unless it changed nothing.
#[test]
fn a_failed_append_or_compaction_is_noted_as_one() {
    let (c, engine) = cold_cluster_with("magoi_failed_kinds", |s| s.block_client.cache_budget = 0);
    let db = partition(&engine, "db", PLAIN);
    // Small appends, committed one at a time, so record 1 has fragments.
    for i in 0..4u8 {
        let mut tx = db.begin().unwrap();
        tx.append(rk(1), &[i; 5]).unwrap();
        tx.commit().unwrap();
    }
    let mut tx = db.begin().unwrap();
    stop_block_servers(&c);
    assert!(matches!(tx.append(rk(2), b"new"), Err(Error::Tree(_))));
    assert!(matches!(tx.compact(rk(1)), Err(Error::Tree(_))));
    let kinds: Vec<_> = tx.edits().collect();
    assert_eq!(
        kinds,
        [(rk(1), EditKind::Compacted), (rk(2), EditKind::Appended)]
    );
    start_block_servers(&c);
    // With the servers back, the compaction runs, and the key stays compacted.
    assert!(tx.compact(rk(1)).unwrap());
    assert_eq!(tx.edits().next(), Some((rk(1), EditKind::Compacted)));
}

/// Which bytes of a record are holes, kept beside a [`FileModel`] within one
/// transaction: the working tree keeps every hole an edit makes until it is flushed.
#[derive(Debug)]
struct HoleMap(Vec<bool>);

impl HoleMap {
    /// A gap between the end and `position` is a hole.
    fn reach(&mut self, position: u64) {
        if position as usize > self.0.len() {
            self.0.resize(position as usize, true);
        }
    }

    fn write(&mut self, position: u64, n: usize) {
        if n == 0 {
            return;
        }
        self.reach(position);
        let at = position as usize;
        let end = (at + n).min(self.0.len());
        self.0.splice(at..end, std::iter::repeat_n(false, n));
    }

    fn insert(&mut self, position: u64, n: usize, hole: bool) {
        if n == 0 {
            return;
        }
        self.reach(position);
        let at = position as usize;
        self.0.splice(at..at, std::iter::repeat_n(hole, n));
    }

    fn delete(&mut self, position: u64, n: u64) {
        let at = position as usize;
        self.0.drain(at..at + n as usize);
    }

    fn truncate(&mut self, len: u64) {
        self.0.resize(len as usize, true);
    }

    fn append(&mut self, n: usize) {
        self.0.extend(std::iter::repeat_n(false, n));
    }

    /// Where `seek_hole` (`hole`) or `seek_data` should land from `from`.
    fn next(&self, from: u64, hole: bool) -> Option<u64> {
        let len = self.0.len() as u64;
        if from >= len {
            return None;
        }
        match self.0[from as usize..].iter().position(|&h| h == hole) {
            Some(i) => Some(from + i as u64),
            None => hole.then_some(len),
        }
    }
}

#[test]
fn seek_data_and_seek_hole_against_a_model() {
    for (n, write_buffer) in [0, 64].into_iter().enumerate() {
        let (_c, engine) = handles_cluster(&format!("magoi_holes_{n}"), write_buffer);
        let db = partition(&engine, "db", PLAIN);
        let mut rng = Rng::new(31 + n as u64);
        let first = rng.bytes(40);
        put_all(&db, &[(1, &first)]);
        let mut model = FileModel {
            bytes: first,
            position: 0,
        };
        let mut holes = HoleMap(vec![false; 40]);
        let mut tx = db.begin().unwrap();
        let mut handle = tx.record_mut(rk(1)).unwrap();
        let mut found = [0; 2];
        for step in 0..400 {
            let context = format!("buffer {write_buffer} step {step}");
            let len = model.len();
            let at = model.position;
            match rng.below(10) {
                0 | 1 => {
                    let data = rng.bytes_upto(12);
                    handle.write_all(&data).unwrap();
                    holes.write(at, data.len());
                    model.write(&data);
                }
                2 => {
                    let to = SeekFrom::Start(rng.upto(len + 30));
                    assert_eq!(handle.seek(to).unwrap(), model.seek(to).unwrap());
                }
                3 => {
                    let n = rng.upto(25);
                    handle.insert_zeros(n).unwrap();
                    holes.insert(at, n as usize, true);
                    model.insert(&vec![0; n as usize]);
                }
                4 => {
                    let data = rng.bytes_upto(6);
                    handle.insert(&data).unwrap();
                    holes.insert(at, data.len(), false);
                    model.insert(&data);
                }
                5 => {
                    let n = rng.upto(10);
                    let fits = model.delete(n);
                    if fits {
                        holes.delete(at, n);
                    }
                    assert_eq!(handle.delete(n).is_ok(), fits, "{context}");
                }
                6 => {
                    let to = rng.upto(len + 30);
                    handle.truncate(to).unwrap();
                    holes.truncate(to);
                    model.truncate(to);
                }
                7 => {
                    let data = rng.bytes_upto(8);
                    handle.append(&data).unwrap();
                    holes.append(data.len());
                    model.append(&data);
                }
                _ => {
                    let from = rng.upto(len + 5);
                    let hole = rng.below(2) == 0;
                    let want = holes.next(from, hole);
                    let got = if hole {
                        handle.seek_hole(from)
                    } else {
                        handle.seek_data(from)
                    }
                    .unwrap();
                    assert_eq!(got, want, "{context}: from {from}, hole {hole}");
                    found[usize::from(hole)] += usize::from(got.is_some());
                    if let Some(to) = got {
                        model.position = to;
                        // What is there reads as the model has it: zeros in a hole.
                        let want = model.read(1);
                        let mut got = vec![0; want.len()];
                        handle.read_exact(&mut got).unwrap();
                        assert_eq!(got, want, "{context}");
                    }
                }
            }
            assert_eq!(handle.len(), model.len(), "{context}");
            assert_eq!(holes.0.len() as u64, model.len(), "{context}");
            assert_eq!(
                handle.stream_position().unwrap(),
                model.position,
                "{context}"
            );
        }
        assert!(found[0] > 10 && found[1] > 10, "searches found {found:?}");
        handle.finish().unwrap();
        assert_eq!(tx.get(rk(1)).unwrap(), model.bytes, "buffer {write_buffer}");
    }
}

/// Holes of at least a leaf stay holes once committed, so a view finds them too.
#[test]
fn a_record_finds_its_holes_in_a_view_and_a_transaction() {
    let (_c, engine) = handles_cluster("magoi_view_holes", 64);
    let db = partition(&engine, "db", PLAIN);
    let mut tx = db.begin().unwrap();
    let mut rec = tx.record_mut(rk(1)).unwrap();
    rec.write_all(&[7; 20]).unwrap();
    rec.seek(SeekFrom::Start(120)).unwrap();
    rec.write_all(&[8; 30]).unwrap();
    rec.insert_zeros(50).unwrap();
    rec.write_all(&[9; 5]).unwrap();
    rec.truncate(300).unwrap();
    // Gathered bytes are applied before a search.
    rec.seek(SeekFrom::Start(205)).unwrap();
    rec.write_all(&[6; 3]).unwrap();
    assert_eq!(rec.seek_hole(200).unwrap(), Some(208));
    rec.finish().unwrap();
    tx.commit().unwrap();
    // 0..20 data, 20..120 a hole, 120..150 data, 150..200 a hole, 200..208 data, and a
    // hole to the end at 300.
    let steps = [
        (0, false, Some(0)),
        (0, true, Some(20)),
        (20, false, Some(120)),
        (119, true, Some(119)),
        (120, true, Some(150)),
        (150, false, Some(200)),
        (200, true, Some(208)),
        (208, false, None),
        (299, true, Some(299)),
        (300, true, None),
        (300, false, None),
    ];
    let view = db.view().unwrap();
    let tx = db.begin().unwrap();
    for mut record in [view.record(rk(1)).unwrap(), tx.record(rk(1)).unwrap()] {
        assert_eq!(record.len(), 300);
        for (from, hole, want) in steps {
            let before = record.stream_position().unwrap();
            let got = if hole {
                record.seek_hole(from)
            } else {
                record.seek_data(from)
            }
            .unwrap();
            assert_eq!(got, want, "from {from}, hole {hole}");
            assert_eq!(record.stream_position().unwrap(), want.unwrap_or(before));
        }
        // After a search the position is where it landed.
        assert_eq!(record.seek_data(20).unwrap(), Some(120));
        let mut byte = [0];
        record.read_exact(&mut byte).unwrap();
        assert_eq!(byte, [8]);
    }
}
