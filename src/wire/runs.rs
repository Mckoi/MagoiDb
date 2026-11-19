//! Lists of allocation ids within one block, sent as runs, and in pieces when long.
//!
//! An id within a block is its `client_id` and `seq` packed into a `u64` (see
//! [`AllocId::local`](super::AllocId::local)). A client numbers its allocations in a
//! block from 0, so a server's ids form a few long runs, `(client_id, first seq,
//! count)`. A list too long for one frame is sent as several pieces, each saying where
//! it starts and how long the whole list is, with a fingerprint of the whole list so
//! that pieces of two different lists are never mixed.

use std::collections::BTreeMap;

use super::{MAX_PAYLOAD, Reader, WireError, Writer, crc32c};

/// Consecutive ids from one client: `first_seq` and the `count - 1` after it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Run {
    pub client_id: u32,
    pub first_seq: u32,
    pub count: u32,
}

/// The bytes one run takes on the wire.
pub const RUN_LEN: usize = 12;

/// The most ids one list may hold, and so the most runs. A block server's
/// `hard_limit` keeps its own list to a quarter of this (see
/// [`BlockServerConfig::validate`](crate::block_server::BlockServerConfig::validate)),
/// so the union of a seal's lists fits as well. A longer list is malformed: it is
/// never completed, so a few bytes on the wire cannot make a receiver expand billions
/// of ids.
pub const MAX_LIST_IDS: u64 = 1 << 24;

/// The most runs in one piece. Small in tests, so that lists span several pieces.
pub const RUNS_PER_PIECE: usize = if cfg!(test) {
    3
} else {
    (MAX_PAYLOAD - 256) / RUN_LEN
};

impl Run {
    /// The ids in the run, in order.
    pub fn ids(self) -> impl Iterator<Item = u64> {
        let base = u64::from(self.client_id) << 32;
        (0..u64::from(self.count)).map(move |n| base | (u64::from(self.first_seq) + n))
    }

    pub(super) fn encode(&self, w: &mut Writer) {
        w.u32(self.client_id);
        w.u32(self.first_seq);
        w.u32(self.count);
    }

    pub(super) fn decode(r: &mut Reader) -> Result<Self, WireError> {
        let run = Run {
            client_id: r.u32()?,
            first_seq: r.u32()?,
            count: r.u32()?,
        };
        if run.count == 0 || u64::from(run.first_seq) + u64::from(run.count) > 1 << 32 {
            return Err(WireError::Invalid("a run is empty or passes the last seq"));
        }
        Ok(run)
    }
}

/// The runs that hold exactly `ids`, which must be sorted and distinct.
pub fn runs_from_ids(ids: impl IntoIterator<Item = u64>) -> Vec<Run> {
    let mut runs: Vec<Run> = Vec::new();
    for id in ids {
        let (client_id, seq) = ((id >> 32) as u32, id as u32);
        if let Some(last) = runs.last_mut()
            && last.client_id == client_id
            && u64::from(last.first_seq) + u64::from(last.count) == u64::from(seq)
        {
            last.count += 1;
            continue;
        }
        runs.push(Run {
            client_id,
            first_seq: seq,
            count: 1,
        });
    }
    runs
}

/// Every id in `runs`, in order.
pub fn ids_of(runs: &[Run]) -> impl Iterator<Item = u64> + '_ {
    runs.iter().flat_map(|run| run.ids())
}

/// How many ids `runs` holds.
pub fn count_of(runs: &[Run]) -> u64 {
    runs.iter().map(|run| u64::from(run.count)).sum()
}

/// The runs holding every id in any of `lists`, merged as [`runs_from_ids`] would
/// merge them, without listing the ids one by one.
pub fn union_of<'a>(lists: impl IntoIterator<Item = &'a [Run]>) -> Vec<Run> {
    let mut all: Vec<Run> = lists.into_iter().flatten().copied().collect();
    all.sort_unstable_by_key(|run| (run.client_id, run.first_seq));
    let mut out: Vec<Run> = Vec::with_capacity(all.len());
    for run in all {
        if let Some(last) = out.last_mut()
            && last.client_id == run.client_id
        {
            let last_end = u64::from(last.first_seq) + u64::from(last.count);
            if u64::from(run.first_seq) <= last_end {
                let end = last_end.max(u64::from(run.first_seq) + u64::from(run.count));
                // Each list holds at most MAX_LIST_IDS ids, so a run merged from fewer
                // than 256 lists holds fewer than 2^32.
                last.count = u32::try_from(end - u64::from(last.first_seq))
                    .expect("a merged run fits in u32");
                continue;
            }
        }
        out.push(run);
    }
    out
}

/// A checksum of a whole list, carried by each of its pieces.
pub fn fingerprint(runs: &[Run]) -> u32 {
    let mut w = Writer::new();
    for run in runs {
        run.encode(&mut w);
    }
    crc32c(&w.into_bytes())
}

/// One piece of a list: where it starts, how many runs the whole list has, and the
/// whole list's fingerprint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Piece {
    pub fingerprint: u32,
    pub offset: u32,
    pub total: u32,
    pub runs: Vec<Run>,
}

/// Cuts `runs` into pieces of at most [`RUNS_PER_PIECE`]. An empty list is one empty
/// piece.
pub fn pieces(runs: &[Run]) -> Vec<Piece> {
    let fingerprint = fingerprint(runs);
    let total = runs.len() as u32;
    if runs.is_empty() {
        return vec![Piece {
            fingerprint,
            offset: 0,
            total,
            runs: Vec::new(),
        }];
    }
    runs.chunks(RUNS_PER_PIECE)
        .enumerate()
        .map(|(n, part)| Piece {
            fingerprint,
            offset: (n * RUNS_PER_PIECE) as u32,
            total,
            runs: part.to_vec(),
        })
        .collect()
}

/// Gathers the pieces of one list, in any order and with repeats.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Pieces {
    fingerprint: Option<u32>,
    total: u32,
    parts: BTreeMap<u32, Vec<Run>>,
}

impl Pieces {
    /// Adds a piece. A piece of another list replaces everything gathered so far.
    pub fn add(&mut self, piece: Piece) {
        if self.fingerprint != Some(piece.fingerprint) || self.total != piece.total {
            *self = Pieces {
                fingerprint: Some(piece.fingerprint),
                total: piece.total,
                parts: BTreeMap::new(),
            };
        }
        self.parts.insert(piece.offset, piece.runs);
    }

    /// The whole list, once every piece has arrived, it matches its fingerprint and it
    /// holds at most [`MAX_LIST_IDS`] ids.
    pub fn complete(&self) -> Option<Vec<Run>> {
        let fingerprint = self.fingerprint?;
        // Space is reserved only for runs that have arrived, never for `total`.
        let mut next = 0usize;
        for (&offset, part) in &self.parts {
            if offset as usize != next {
                return None;
            }
            next += part.len();
        }
        if next != self.total as usize {
            return None;
        }
        let runs: Vec<Run> = self.parts.values().flatten().copied().collect();
        (self::fingerprint(&runs) == fingerprint && count_of(&runs) <= MAX_LIST_IDS).then_some(runs)
    }
}

#[cfg(test)]
mod tests;
