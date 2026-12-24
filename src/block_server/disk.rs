//! The disk worker: a thread that does a block server's slow file work, so that the
//! server's own thread never waits for it.
//!
//! It builds a sealed file from an open one (`BuildSealed`), checks a copied sealed
//! file (`CheckSealed`), scrubs a sealed file in place (`ScrubSealed`), and writes a new
//! sealed file that leaves out some of an old one's allocations (`RewriteSealed`). It
//! answers each with `SealedBuilt`. It never renames
//! a file, and deletes only its own temporary file after a write of it failed: the
//! server does the rest, because a worker it has replaced may still be running. Each
//! job writes only its own temporary file, named by the job's id, and the worker
//! holds no file open between jobs.

use std::path::PathBuf;
use std::time::Duration;

use super::{
    BUILD_EXTENSION, FETCH_EXTENSION, OPEN_EXTENSION, SEALED_EXTENSION, block_path, sealed,
    temp_path,
};
use crate::transport::Endpoint;
use crate::wire::disk::{DiskOutcome, MAX_DAMAGED, RowPieces, SealRow, row_pieces};
use crate::wire::runs::Pieces;
use crate::wire::{AllocId, Message, Run, allocation_checksum, decode_frame, encode_frame};

/// The worker's state between messages.
#[derive(Debug)]
pub(crate) struct DiskWorker {
    /// The server's directory.
    dir: PathBuf,
    /// The rows of the build job being gathered.
    gathering: Option<(u64, RowPieces<SealRow>)>,
    /// The list of what to keep of the rewrite being gathered, with its job.
    keeping: Option<(u64, Pieces)>,
    /// The last job answered and its answer, given again for a repeated job.
    last: Option<(u64, Vec<Message>)>,
}

impl DiskWorker {
    pub(crate) fn new(dir: PathBuf) -> Self {
        Self {
            dir,
            gathering: None,
            keeping: None,
            last: None,
        }
    }

    /// Takes one message from the server, and returns the answer once a job is whole
    /// and done.
    pub(crate) fn handle(&mut self, message: Message) -> Option<Vec<Message>> {
        match message {
            Message::BuildSealed {
                job,
                block_id,
                chunk_size,
                sync,
                rows,
            } => {
                if let Some((answered, answer)) = &self.last
                    && *answered == job
                {
                    // A repeated job, answered once for its whole resend.
                    return (rows.offset == 0).then(|| answer.clone());
                }
                match &mut self.gathering {
                    Some((gathering, _)) if *gathering == job => {}
                    _ => self.gathering = Some((job, RowPieces::default())),
                }
                let (_, pieces) = self.gathering.as_mut().expect("set above");
                pieces.add(rows);
                let rows = pieces.complete()?;
                self.gathering = None;
                let answer = self.build(job, block_id, &rows, chunk_size as usize, sync);
                self.last = Some((job, answer.clone()));
                Some(answer)
            }
            Message::CheckSealed {
                job,
                block_id,
                sync,
            } => {
                if let Some((answered, answer)) = &self.last
                    && *answered == job
                {
                    return Some(answer.clone());
                }
                let path = temp_path(&self.dir, block_id, job, FETCH_EXTENSION);
                let answer = match sealed::check(&path, block_id, sync) {
                    Ok(written) => sealed_answer(job, &written),
                    Err(_) => failed(job),
                };
                self.last = Some((job, answer.clone()));
                Some(answer)
            }
            Message::ScrubSealed {
                job,
                block_id,
                length,
                checksum,
            } => {
                if let Some((answered, answer)) = &self.last
                    && *answered == job
                {
                    return Some(answer.clone());
                }
                let path = block_path(&self.dir, block_id, SEALED_EXTENSION);
                let answer = match sealed::scrub(&path, block_id, length, checksum) {
                    Ok(whole) => vec![Message::SealedBuilt {
                        job,
                        outcome: DiskOutcome::Scrubbed { whole },
                    }],
                    Err(_) => failed(job),
                };
                self.last = Some((job, answer.clone()));
                Some(answer)
            }
            Message::RewriteSealed {
                job,
                block_id,
                length,
                checksum,
                chunk_size,
                sync,
                keep,
            } => {
                if let Some((answered, answer)) = &self.last
                    && *answered == job
                {
                    return (keep.offset == 0).then(|| answer.clone());
                }
                match &mut self.keeping {
                    Some((keeping, _)) if *keeping == job => {}
                    _ => self.keeping = Some((job, Pieces::default())),
                }
                let (_, pieces) = self.keeping.as_mut().expect("set above");
                pieces.add(keep);
                let keep = pieces.complete()?;
                self.keeping = None;
                let version = (length, checksum);
                let answer = self.rewrite(job, block_id, version, &keep, chunk_size, sync);
                self.last = Some((job, answer.clone()));
                Some(answer)
            }
            _ => None,
        }
    }

    /// Writes a new sealed file with only what is in `keep` under the job's temporary name.
    fn rewrite(
        &self,
        job: u64,
        block_id: u64,
        version: (u64, u32),
        keep: &[Run],
        chunk_size: u32,
        sync: bool,
    ) -> Vec<Message> {
        let path = block_path(&self.dir, block_id, SEALED_EXTENSION);
        let tmp = temp_path(&self.dir, block_id, job, BUILD_EXTENSION);
        let size = chunk_size as usize;
        let outcome = match sealed::rewrite(&path, &tmp, block_id, version, keep, size, sync) {
            Ok(sealed::Rewrite::Written(written)) => return sealed_answer(job, &written),
            Ok(sealed::Rewrite::Missing(mut ids)) => {
                ids.truncate(MAX_DAMAGED);
                DiskOutcome::Damaged { ids }
            }
            Ok(sealed::Rewrite::Damaged) => DiskOutcome::Scrubbed { whole: false },
            Err(_) => {
                let _ = std::fs::remove_file(&tmp);
                DiskOutcome::Failed
            }
        };
        vec![Message::SealedBuilt { job, outcome }]
    }

    /// Reads each allocation of the open file at its row's offset and checks it, then
    /// writes the sealed file under the job's temporary name.
    fn build(
        &self,
        job: u64,
        block_id: u64,
        rows: &[SealRow],
        chunk_size: usize,
        sync: bool,
    ) -> Vec<Message> {
        let open = block_path(&self.dir, block_id, OPEN_EXTENSION);
        // An open file is at most the hard limit, so it is read whole.
        let Ok(bytes) = std::fs::read(&open) else {
            return failed(job);
        };
        let mut allocations = Vec::with_capacity(rows.len());
        let mut damaged = Vec::new();
        for row in rows {
            let id = AllocId::from_local(block_id, row.id);
            let start = row.offset as usize;
            let data = start
                .checked_add(row.length as usize)
                .and_then(|end| bytes.get(start..end));
            match data {
                Some(data) if allocation_checksum(id, data) == row.checksum => {
                    allocations.push((row.id, data.to_vec()));
                }
                _ => damaged.push(row.id),
            }
        }
        drop(bytes);
        if !damaged.is_empty() {
            damaged.truncate(MAX_DAMAGED);
            return vec![Message::SealedBuilt {
                job,
                outcome: DiskOutcome::Damaged { ids: damaged },
            }];
        }
        let tmp = temp_path(&self.dir, block_id, job, BUILD_EXTENSION);
        match sealed::write(&tmp, block_id, &allocations, chunk_size, sync) {
            Ok(written) => sealed_answer(job, &written),
            Err(_) => {
                let _ = std::fs::remove_file(&tmp);
                failed(job)
            }
        }
    }
}

fn sealed_answer(job: u64, written: &sealed::Written) -> Vec<Message> {
    row_pieces(&written.rows)
        .into_iter()
        .map(|table| Message::SealedBuilt {
            job,
            outcome: DiskOutcome::Sealed {
                length: written.length,
                checksum: written.checksum,
                codec: written.codec.as_u8(),
                table,
            },
        })
        .collect()
}

fn failed(job: u64) -> Vec<Message> {
    vec![Message::SealedBuilt {
        job,
        outcome: DiskOutcome::Failed,
    }]
}

/// The worker's loop: answers each job that arrives on `jobs`, until `jobs` is closed.
pub(crate) fn run<E: Endpoint>(jobs: E, dir: PathBuf) {
    let mut worker = DiskWorker::new(dir);
    loop {
        let Some((sender, frame)) = jobs.recv(Duration::from_secs(3600)) else {
            if jobs.is_closed() {
                return;
            }
            continue;
        };
        let Ok(frame) = decode_frame(&frame) else {
            continue;
        };
        if frame.from != sender {
            continue;
        }
        let Some(answer) = worker.handle(frame.message) else {
            continue;
        };
        if jobs.is_closed() {
            return;
        }
        for message in answer {
            jobs.send(sender, encode_frame(frame.request_id, jobs.id(), &message));
        }
    }
}
