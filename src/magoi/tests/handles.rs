//! Record handles, against a model of a record that acts as a file does.

use std::io::{BufRead, BufReader, BufWriter, Read, Seek, SeekFrom, Write};

use super::*;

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
}

fn handles_cluster(name: &str, write_buffer: usize) -> (SimCluster, Magoi<SimConnector>) {
    let c = cluster(name);
    let magoi = c.magoi(Settings {
        write_buffer,
        ..settings()
    });
    (c, magoi)
}

#[test]
fn read_write_and_seek_against_a_model() {
    for (n, write_buffer) in [0, 5, 64].into_iter().enumerate() {
        let (_c, magoi) = handles_cluster(&format!("magoi_handles_{n}"), write_buffer);
        let db = partition(&magoi, "db", RECORDS);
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
            match rng.below(12) {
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
                    let n = rng.upto(8);
                    let fits = model.delete(n);
                    let result = handle.delete(n);
                    assert_eq!(result.is_ok(), fits, "{context}: {result:?}");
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
    let (_c, magoi) = handles_cluster("magoi_bufread", 64);
    let db = partition(&magoi, "db", RECORDS);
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
    let (_c, magoi) = handles_cluster("magoi_runs", 64);
    let db = partition(&magoi, "db", RECORDS);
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
    let (_c, magoi) = handles_cluster("magoi_one_run", 64);
    let db = partition(&magoi, "db", RECORDS);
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
    let (_c, magoi) = handles_cluster("magoi_seeks", 64);
    let db = partition(&magoi, "db", RECORDS);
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
fn a_record_cut_to_nothing_is_gone_and_system_keys_open_for_reading_only() {
    let (_c, magoi) = handles_cluster("magoi_cut", 64);
    let db = partition(&magoi, "db", RECORDS);
    put_all(&db, &[(1, b"abc")]);
    let mut tx = db.begin().unwrap();
    let mut handle = tx.record_mut(rk(1)).unwrap();
    handle.truncate(0).unwrap();
    handle.finish().unwrap();
    assert_eq!(tx.len(rk(1)).unwrap(), 0);
    assert!(matches!(
        tx.record_mut(WRITE_SET),
        Err(Error::SystemKey(key)) if key == WRITE_SET
    ));
    // The write set of the commit before, which `record` can read.
    assert_eq!(tx.record(WRITE_SET).unwrap().len(), 16);
    tx.commit().unwrap();
    assert_eq!(get(&db, 1), b"");
}

#[test]
fn a_handle_that_only_reads_notes_nothing() {
    let (_c, magoi) = handles_cluster("magoi_reader", 64);
    let db = partition(&magoi, "db", RECORDS);
    put_all(&db, &[(1, b"abc")]);
    let mut tx = db.begin().unwrap();
    let mut handle = tx.record_mut(rk(1)).unwrap();
    let mut all = Vec::new();
    handle.read_to_end(&mut all).unwrap();
    handle.seek(SeekFrom::Start(1)).unwrap();
    handle.finish().unwrap();
    assert_eq!(all, b"abc");
    assert_eq!(tx.noted().unwrap(), []);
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

fn cold_cluster(name: &str) -> (SimCluster, Magoi<SimConnector>) {
    cold_cluster_with(name, |_| {})
}

/// [`cold_cluster`], with other settings changed by `change`.
fn cold_cluster_with(
    name: &str,
    change: impl FnOnce(&mut Settings),
) -> (SimCluster, Magoi<SimConnector>) {
    let c = cluster(name);
    let mut settings = Settings {
        block_client: ClientConfig {
            neighbours: false,
            ..sim_client_config()
        },
        ..settings()
    };
    change(&mut settings);
    let magoi = c.magoi(settings);
    (c, magoi)
}

fn start_block_servers(c: &SimCluster) {
    for i in 0..3 {
        c.start_server(i);
    }
    c.network.run_for(Duration::from_secs(1));
}

#[test]
fn a_dropped_handles_failure_is_returned_by_commit() {
    let (c, magoi) = cold_cluster("magoi_dropped_handle");
    let db = partition(&magoi, "db", RECORDS);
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
    let (c, magoi) = cold_cluster("magoi_finish_fails");
    let db = partition(&magoi, "db", RECORDS);
    let mut tx = tx_on_a_cold_record(&db);
    let base = tx.base();
    let mut handle = tx.record_mut(rk(1)).unwrap();
    stop_block_servers(&c);
    handle.seek(SeekFrom::Start(40)).unwrap();
    handle.write_all(b"new").unwrap();
    assert!(matches!(handle.finish(), Err(Error::Tree(_))));
    // Reported once: the transaction has nothing left to fail, and nothing pending.
    assert_eq!(tx.commit().unwrap(), base);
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
        let (c, magoi) = cold_cluster(&format!("magoi_failed_{name}"));
        let db = partition(&magoi, "db", RECORDS);
        let mut tx = tx_on_a_cold_record(&db);
        let mut handle = tx.record_mut(rk(1)).unwrap();
        handle.seek(SeekFrom::Start(40)).unwrap();
        stop_block_servers(&c);
        assert!(matches!(edit(&mut handle), Err(Error::Tree(_))), "{name}");
        assert_eq!(handle.len(), 100, "{name}");
        assert_eq!(handle.stream_position().unwrap(), 40, "{name}");
        start_block_servers(&c);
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
        let (c, magoi) = cold_cluster_with(&format!("magoi_pieces_{large_write}"), |s| {
            s.tree_memory_budget = 64;
        });
        let db = partition(&magoi, "db", RECORDS);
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
        handle.delete(10).unwrap();
        assert_eq!(handle.len(), len - 10);
        handle.finish().unwrap();
        assert_eq!(tx.len(rk(1)).unwrap(), len - 10);
    }
}

/// With no cache, a failed edit cannot read the length again either: the handle reads
/// it at its next operation.
#[test]
fn a_length_that_cannot_be_read_again_is_read_at_the_next_operation() {
    let (c, magoi) = cold_cluster_with("magoi_stale_length", |s| s.block_client.cache_budget = 0);
    let db = partition(&magoi, "db", RECORDS);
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
    handle.delete(5).unwrap();
    handle.finish().unwrap();
    assert_eq!(tx.len(rk(1)).unwrap(), 95);
}

/// A gathered run that fails to apply is dropped, and the position goes back to where
/// it started, whether the apply came from a full buffer or from `flush`.
#[test]
fn a_dropped_run_takes_the_position_back_to_its_start() {
    for by_flush in [false, true] {
        let (c, magoi) = cold_cluster(&format!("magoi_dropped_run_{by_flush}"));
        let db = partition(&magoi, "db", RECORDS);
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
        handle.finish().unwrap();
        assert_eq!(tx.get(rk(1)).unwrap(), [7; 100]);
    }
}
