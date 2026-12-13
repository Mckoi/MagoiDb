//! The frames a connection has to send, from every thread that answers to the one that writes.
//!
//! A worker waits while more than [`WAIT_PAST`] is queued, which slows only the transactions that
//! send. The session never waits: past [`CLOSE_PAST`] of its own answers not taken, the
//! connection is closed. The two are counted apart, since a worker's one frame can be longer than
//! either.

use std::collections::VecDeque;
use std::sync::{Condvar, Mutex, MutexGuard};

use magoidb::engine::StopFlag;

use crate::lock;
use crate::stream::{TICK, Writer};

/// The bytes queued past which a worker waits.
pub(crate) const WAIT_PAST: usize = 1 << 20;

/// The bytes of the session's own answers queued past which the connection is closed.
pub(crate) const CLOSE_PAST: usize = 4 << 20;

/// About the most bytes written at a time, where frames are shorter.
const GATHERED: usize = 64 << 10;

#[derive(Default)]
struct State {
    /// Each frame, and whether it is the session's own.
    frames: VecDeque<(Vec<u8>, bool)>,
    /// The bytes not sent yet: all of them, and the session's.
    bytes: usize,
    own: usize,
    /// Whether TLS has something of its own to send.
    flush: bool,
    /// Nothing more comes: what is queued is sent, and the sending half ended.
    finished: bool,
    /// Nothing more is sent.
    closed: bool,
}

#[derive(Default)]
pub(crate) struct Outgoing {
    state: Mutex<State>,
    /// Something to send, for the writer.
    more: Condvar,
    /// Room, or the end, for the workers.
    room: Condvar,
}

/// Why a worker's frame was not sent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Unsent {
    /// The connection is closed.
    Closed,
    /// The request's flag is set.
    Stopped,
}

impl Outgoing {
    fn lock(&self) -> MutexGuard<'_, State> {
        lock(&self.state)
    }

    /// Queues a worker's `frame` once there is room, or `stop` is set.
    pub(crate) fn send(&self, frame: Vec<u8>, stop: Option<&StopFlag>) -> Result<(), Unsent> {
        let mut state = self.lock();
        loop {
            if state.closed || state.finished {
                return Err(Unsent::Closed);
            }
            if stop.is_some_and(|stop| stop.reason().is_some()) {
                return Err(Unsent::Stopped);
            }
            if state.bytes <= WAIT_PAST {
                break;
            }
            let waited = self.room.wait_timeout(state, TICK);
            state = waited.unwrap_or_else(|e| e.into_inner()).0;
        }
        self.push(state, frame, false);
        Ok(())
    }

    /// Queues the session's `frame`.
    pub(crate) fn send_now(&self, frame: Vec<u8>) {
        let state = self.lock();
        if state.closed || state.finished {
            return;
        }
        if state.own + frame.len() > CLOSE_PAST {
            drop(state);
            self.close();
            return;
        }
        self.push(state, frame, true);
    }

    fn push(&self, mut state: MutexGuard<'_, State>, frame: Vec<u8>, own: bool) {
        state.bytes += frame.len();
        if own {
            state.own += frame.len();
        }
        state.frames.push_back((frame, own));
        drop(state);
        self.more.notify_one();
    }

    /// Has the writer send what TLS has of its own.
    pub(crate) fn flush(&self) {
        self.lock().flush = true;
        self.more.notify_one();
    }

    /// Queues `frame` as the last.
    pub(crate) fn finish_with(&self, frame: Vec<u8>) {
        let mut state = self.lock();
        if !state.closed && !state.finished {
            state.finished = true;
            self.push(state, frame, true);
            self.room.notify_all();
        }
    }

    /// Sends nothing more.
    pub(crate) fn close(&self) {
        let mut state = self.lock();
        state.closed = true;
        state.frames.clear();
        drop(state);
        self.more.notify_all();
        self.room.notify_all();
    }

    /// Whether a worker that sends now waits.
    pub(crate) fn is_full(&self) -> bool {
        let state = self.lock();
        !state.closed && state.bytes > WAIT_PAST
    }

    pub(crate) fn is_closed(&self) -> bool {
        self.lock().closed
    }

    /// The writer's work: sends what is queued, until the connection ends.
    pub(crate) fn write_to(&self, mut writer: Writer) {
        let ended = self.write_until_end(&mut writer);
        if ended {
            let _ = writer.finish();
        }
        // Whoever waits for room finds out.
        self.close();
    }

    /// Whether the end was [`finish_with`](Self::finish_with)'s, and all of it sent.
    fn write_until_end(&self, writer: &mut Writer) -> bool {
        let mut piece = Vec::new();
        loop {
            piece.clear();
            let mut own = 0;
            let mut state = self.lock();
            while state.frames.is_empty() && !state.flush {
                if state.closed || state.finished {
                    return !state.closed;
                }
                state = self.more.wait(state).unwrap_or_else(|e| e.into_inner());
            }
            if state.closed {
                return false;
            }
            state.flush = false;
            while let Some((frame, _)) = state.frames.front() {
                if !piece.is_empty() && piece.len() + frame.len() > GATHERED {
                    break;
                }
                let (frame, of_session) = state.frames.pop_front().expect("the front");
                if of_session {
                    own += frame.len();
                }
                if piece.is_empty() {
                    piece = frame;
                } else {
                    piece.extend_from_slice(&frame);
                }
            }
            drop(state);
            if writer.send(&piece).is_err() {
                return false;
            }
            let mut state = self.lock();
            state.bytes -= piece.len();
            state.own -= own;
            let room = state.bytes <= WAIT_PAST;
            drop(state);
            if room {
                self.room.notify_all();
            }
        }
    }
}
