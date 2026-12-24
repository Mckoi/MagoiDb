//! What a block server and its disk worker send each other: the rows of a build job
//! and the chunk table of a sealed file, each sent in pieces when a list is longer
//! than a frame holds. Also what its read workers are asked and answer.

use std::collections::BTreeMap;

use super::{MAX_PAYLOAD, NodeId, Reader, WireError, Writer, crc32c};

/// One fixed-length row of a list sent in pieces.
pub trait Row: Sized + Clone {
    /// The encoded length.
    const LEN: usize;
    fn encode(&self, w: &mut Writer);
    fn decode(r: &mut Reader) -> Result<Self, WireError>;
}

/// One allocation of a build: where it lies in the open file, and its checksum.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SealRow {
    /// Its id within the block.
    pub id: u64,
    /// The offset of its bytes in the open file.
    pub offset: u64,
    pub length: u32,
    pub checksum: u32,
}

impl Row for SealRow {
    const LEN: usize = 24;

    fn encode(&self, w: &mut Writer) {
        w.u64(self.id);
        w.u64(self.offset);
        w.u32(self.length);
        w.u32(self.checksum);
    }

    fn decode(r: &mut Reader) -> Result<Self, WireError> {
        Ok(SealRow {
            id: r.u64()?,
            offset: r.u64()?,
            length: r.u32()?,
            checksum: r.u32()?,
        })
    }
}

/// One row of a sealed file's chunk table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TableRow {
    /// The id, within the block, of the chunk's first allocation.
    pub first: u64,
    pub offset: u64,
    pub stored: u32,
    pub raw: u32,
    pub checksum: u32,
}

impl Row for TableRow {
    const LEN: usize = 28;

    fn encode(&self, w: &mut Writer) {
        w.u64(self.first);
        w.u64(self.offset);
        w.u32(self.stored);
        w.u32(self.raw);
        w.u32(self.checksum);
    }

    fn decode(r: &mut Reader) -> Result<Self, WireError> {
        Ok(TableRow {
            first: r.u64()?,
            offset: r.u64()?,
            stored: r.u32()?,
            raw: r.u32()?,
            checksum: r.u32()?,
        })
    }
}

/// The most rows of any list: room for the most allocations a block can hold.
pub const MAX_ROWS: u32 = 1 << 24;

/// One piece of a list of rows: `rows` start at row `offset` of a list of `total`
/// rows, which as a whole has `fingerprint`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RowPiece<T> {
    pub fingerprint: u32,
    pub offset: u32,
    pub total: u32,
    pub rows: Vec<T>,
}

impl<T: Row> RowPiece<T> {
    pub(super) fn encode(&self, w: &mut Writer) {
        w.u32(self.fingerprint);
        w.u32(self.offset);
        w.u32(self.total);
        w.u32(self.rows.len() as u32);
        for row in &self.rows {
            row.encode(w);
        }
    }

    pub(super) fn decode(r: &mut Reader) -> Result<Self, WireError> {
        let fingerprint = r.u32()?;
        let offset = r.u32()?;
        let total = r.u32()?;
        let n = r.count(T::LEN)?;
        if total > MAX_ROWS || u64::from(offset) + n as u64 > u64::from(total) {
            return Err(WireError::Invalid("a piece of rows lies outside its list"));
        }
        let rows = (0..n).map(|_| T::decode(r)).collect::<Result<_, _>>()?;
        Ok(RowPiece {
            fingerprint,
            offset,
            total,
            rows,
        })
    }
}

/// How many rows go in one piece. Small in tests, so that lists take several pieces.
fn rows_per_piece<T: Row>() -> usize {
    if cfg!(test) {
        3
    } else {
        (MAX_PAYLOAD - 256) / T::LEN
    }
}

/// CRC-32C over every row, encoded.
pub fn fingerprint<T: Row>(rows: &[T]) -> u32 {
    let mut w = Writer::new();
    for row in rows {
        row.encode(&mut w);
    }
    crc32c(&w.into_bytes())
}

/// `rows` in pieces that each fit in a frame. An empty list is one empty piece.
pub fn row_pieces<T: Row>(rows: &[T]) -> Vec<RowPiece<T>> {
    let fingerprint = fingerprint(rows);
    let total = rows.len() as u32;
    let per = rows_per_piece::<T>();
    if rows.is_empty() {
        return vec![RowPiece {
            fingerprint,
            offset: 0,
            total,
            rows: Vec::new(),
        }];
    }
    rows.chunks(per)
        .enumerate()
        .map(|(i, chunk)| RowPiece {
            fingerprint,
            offset: (i * per) as u32,
            total,
            rows: chunk.to_vec(),
        })
        .collect()
}

/// The pieces of one list as they arrive, in any order.
#[derive(Debug, Clone)]
pub struct RowPieces<T> {
    fingerprint: Option<u32>,
    total: u32,
    parts: BTreeMap<u32, Vec<T>>,
}

impl<T> Default for RowPieces<T> {
    fn default() -> Self {
        Self {
            fingerprint: None,
            total: 0,
            parts: BTreeMap::new(),
        }
    }
}

impl<T: Row> RowPieces<T> {
    /// Adds a piece. A piece of another list replaces everything gathered so far.
    pub fn add(&mut self, piece: RowPiece<T>) {
        if self.fingerprint != Some(piece.fingerprint) || self.total != piece.total {
            *self = RowPieces {
                fingerprint: Some(piece.fingerprint),
                total: piece.total,
                parts: BTreeMap::new(),
            };
        }
        self.parts.insert(piece.offset, piece.rows);
    }

    /// The whole list, once every piece has arrived and it matches its fingerprint.
    pub fn complete(&self) -> Option<Vec<T>> {
        let fingerprint = self.fingerprint?;
        let mut rows: Vec<T> = Vec::new();
        for (&offset, part) in &self.parts {
            if offset as usize != rows.len() {
                return None;
            }
            rows.extend(part.iter().cloned());
        }
        (rows.len() == self.total as usize && self::fingerprint(&rows) == fingerprint)
            .then_some(rows)
    }
}

/// A disk worker's answer to a job.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DiskOutcome {
    /// The sealed file is written, synced and closed, under the job's temporary name,
    /// or the copied file checks out. One piece of its chunk table: a long table takes
    /// several answers, each repeating the file's length, checksum and codec.
    Sealed {
        length: u64,
        checksum: u32,
        codec: u8,
        table: RowPiece<TableRow>,
    },
    /// A build found that these allocations fail their checksums in the open file, or a
    /// rewrite found that the sealed file does not hold these ids it was to keep. No sealed
    /// file was written. At most as many as fit in one frame.
    Damaged { ids: Vec<u64> },
    /// The job could not be done: a file could not be read or written, or a copy does
    /// not check out.
    Failed,
    /// A scrubbed sealed file is `whole`: it holds together, matches its file checksum
    /// and is the version asked about. Not whole means it is damaged. A rewrite answers
    /// this too, with `whole` false, if the file it was to read is damaged.
    Scrubbed { whole: bool },
}

/// The most damaged ids one answer lists.
pub const MAX_DAMAGED: usize = (MAX_PAYLOAD - 256) / 8;

impl DiskOutcome {
    pub(super) fn encode(&self, w: &mut Writer) {
        match self {
            DiskOutcome::Sealed {
                length,
                checksum,
                codec,
                table,
            } => {
                w.u8(0);
                w.u64(*length);
                w.u32(*checksum);
                w.u8(*codec);
                table.encode(w);
            }
            DiskOutcome::Damaged { ids } => {
                w.u8(1);
                w.u32(ids.len() as u32);
                for id in ids {
                    w.u64(*id);
                }
            }
            DiskOutcome::Failed => w.u8(2),
            DiskOutcome::Scrubbed { whole } => {
                w.u8(3);
                w.bool(*whole);
            }
        }
    }

    pub(super) fn decode(r: &mut Reader) -> Result<Self, WireError> {
        match r.u8()? {
            0 => Ok(DiskOutcome::Sealed {
                length: r.u64()?,
                checksum: r.u32()?,
                codec: r.u8()?,
                table: RowPiece::decode(r)?,
            }),
            1 => {
                let n = r.count(8)?;
                let ids = (0..n).map(|_| r.u64()).collect::<Result<_, _>>()?;
                Ok(DiskOutcome::Damaged { ids })
            }
            2 => Ok(DiskOutcome::Failed),
            3 => Ok(DiskOutcome::Scrubbed { whole: r.bool()? }),
            _ => Err(WireError::Invalid("unknown disk outcome")),
        }
    }
}

/// What a read worker makes of the bytes it reads from a sealed file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReadTask {
    /// The bytes as they are stored, sent back to the server.
    Stored,
    /// A client's read of allocation `local` of the block, answered by the worker
    /// itself to `client`, under the client's `request_id`: with the chunk read as it
    /// is stored if `neighbours`, and otherwise with the allocation found in it, the
    /// chunk being `raw` bytes once decompressed with `codec` and having the checksum
    /// `checksum`.
    Answer {
        client: NodeId,
        request_id: u64,
        neighbours: bool,
        codec: u8,
        raw: u32,
        checksum: u32,
        local: u64,
    },
}

impl ReadTask {
    pub(super) fn encode(&self, w: &mut Writer) {
        match self {
            ReadTask::Stored => w.u8(0),
            ReadTask::Answer {
                client,
                request_id,
                neighbours,
                codec,
                raw,
                checksum,
                local,
            } => {
                w.u8(1);
                w.u64(client.0);
                w.u64(*request_id);
                w.bool(*neighbours);
                w.u8(*codec);
                w.u32(*raw);
                w.u32(*checksum);
                w.u64(*local);
            }
        }
    }

    pub(super) fn decode(r: &mut Reader) -> Result<Self, WireError> {
        match r.u8()? {
            0 => Ok(ReadTask::Stored),
            1 => Ok(ReadTask::Answer {
                client: NodeId(r.u64()?),
                request_id: r.u64()?,
                neighbours: r.bool()?,
                codec: r.u8()?,
                raw: r.u32()?,
                checksum: r.u32()?,
                local: r.u64()?,
            }),
            _ => Err(WireError::Invalid("unknown read task")),
        }
    }
}

/// A read worker's answer to a job, to the server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReadOutcome {
    /// The bytes as they are stored, for [`ReadTask::Stored`].
    Stored { bytes: Vec<u8> },
    /// The worker has answered the client, for [`ReadTask::Answer`].
    Answered,
    /// The file could not be read, and no client was answered.
    Failed,
}

impl ReadOutcome {
    pub(super) fn encode(&self, w: &mut Writer) {
        match self {
            ReadOutcome::Stored { bytes } => {
                w.u8(0);
                w.bytes(bytes);
            }
            ReadOutcome::Answered => w.u8(1),
            ReadOutcome::Failed => w.u8(2),
        }
    }

    pub(super) fn decode(r: &mut Reader) -> Result<Self, WireError> {
        match r.u8()? {
            0 => Ok(ReadOutcome::Stored { bytes: r.bytes()? }),
            1 => Ok(ReadOutcome::Answered),
            2 => Ok(ReadOutcome::Failed),
            _ => Err(WireError::Invalid("unknown read outcome")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rows(n: u64) -> Vec<SealRow> {
        (0..n)
            .map(|i| SealRow {
                id: i << 3,
                offset: 16 + i * 40,
                length: i as u32,
                checksum: i as u32 * 7,
            })
            .collect()
    }

    #[test]
    fn rows_in_pieces_gather_in_any_order() {
        for n in [0, 1, 3, 4, 10] {
            let list = rows(n);
            let mut pieces = row_pieces(&list);
            assert_eq!(pieces.len(), (n as usize).div_ceil(3).max(1));
            pieces.reverse();
            let mut gathered = RowPieces::default();
            for (i, piece) in pieces.into_iter().enumerate() {
                let last = i + 1 == (n as usize).div_ceil(3).max(1);
                gathered.add(piece);
                assert_eq!(gathered.complete().is_some(), last, "n {n}");
            }
            assert_eq!(gathered.complete(), Some(list));
        }
    }

    #[test]
    fn a_piece_of_another_list_starts_again() {
        let mut gathered = RowPieces::default();
        let a = row_pieces(&rows(5));
        let b = row_pieces(&rows(4));
        gathered.add(a[0].clone());
        gathered.add(b[0].clone());
        gathered.add(b[1].clone());
        assert_eq!(gathered.complete(), Some(rows(4)));
        gathered.add(a[1].clone());
        assert_eq!(gathered.complete(), None);
        gathered.add(a[0].clone());
        assert_eq!(gathered.complete(), Some(rows(5)));
    }
}
