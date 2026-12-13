//! The threads transactions run on. They are kept: starting one took longer than a small
//! transaction (`docs/sql-server-plan.md`, section 5).

use std::collections::VecDeque;
use std::sync::{Arc, Condvar, Mutex};
use std::thread;

use crate::lock;

/// The stack of a worker: the tests hold the deepest statement to 1 MiB.
pub(crate) const STACK: usize = 2 << 20;

type Job = Box<dyn FnOnce() + Send>;

#[derive(Default)]
struct State {
    jobs: VecDeque<Job>,
    idle: usize,
    over: bool,
}

/// Dropped, its threads end once they have no more to do.
#[derive(Default)]
pub(crate) struct Pool {
    shared: Arc<(Mutex<State>, Condvar)>,
}

impl Pool {
    /// Runs `job` on a thread kept from an earlier one, or on a new one. False if no thread
    /// could be started, and the job is dropped.
    pub(crate) fn run(&self, job: impl FnOnce() + Send + 'static) -> bool {
        let (state, more) = &*self.shared;
        let mut state = lock(state);
        if state.idle <= state.jobs.len() {
            let shared = Arc::clone(&self.shared);
            let started = thread::Builder::new()
                .name("magoidb-server worker".into())
                .stack_size(STACK)
                .spawn(move || work(&shared));
            if started.is_err() {
                return false;
            }
        }
        state.jobs.push_back(Box::new(job));
        drop(state);
        more.notify_one();
        true
    }
}

impl Drop for Pool {
    fn drop(&mut self) {
        let (state, more) = &*self.shared;
        lock(state).over = true;
        more.notify_all();
    }
}

fn work((state, more): &(Mutex<State>, Condvar)) {
    let mut held = lock(state);
    loop {
        if let Some(job) = held.jobs.pop_front() {
            drop(held);
            job();
            held = lock(state);
            continue;
        }
        if held.over {
            return;
        }
        held.idle += 1;
        held = more.wait(held).unwrap_or_else(|e| e.into_inner());
        held.idle -= 1;
    }
}
