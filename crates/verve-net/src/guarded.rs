//! A request's sink, shared by the task that serves the request and the table `cancel` reaches it
//! through, so that `cancel` can take it away from a task that is running.

use std::mem;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use crate::Sink;

enum State {
    Ready(Box<dyn Sink>),
    /// The task has the sink out, in a call.
    Calling,
    /// Finished, or withdrawn by `cancel`: every call does nothing.
    Done,
}

/// The sink of a request. Only the task of the request calls it, one call after another; `cancel`
/// withdraws it. Once `withdraw` has returned no call starts, whatever the task is doing, and the
/// sink is dropped; a call already running goes on to its end.
///
/// The lock is not held while the sink runs, so a sink may call `cancel` itself.
#[derive(Clone)]
pub(crate) struct Guarded(Arc<Mutex<State>>);

impl Guarded {
    pub(crate) fn new(sink: Box<dyn Sink>) -> Self {
        Self(Arc::new(Mutex::new(State::Ready(sink))))
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The sink for one call: nothing when the request is finished or withdrawn.
    fn lend(&self) -> Option<Box<dyn Sink>> {
        let mut state = self.state();
        match mem::replace(&mut *state, State::Calling) {
            State::Ready(sink) => Some(sink),
            other => {
                *state = other;
                None
            }
        }
    }

    /// The sink after a call: kept unless it was withdrawn meanwhile, when it is dropped.
    fn take_back(&self, sink: Box<dyn Sink>) {
        let stale = {
            let mut state = self.state();
            if matches!(*state, State::Calling) {
                *state = State::Ready(sink);
                None
            } else {
                Some(sink)
            }
        };
        drop(stale);
    }

    /// The sink for its last call: nothing when the request is finished or withdrawn.
    fn finish(&self) -> Option<Box<dyn Sink>> {
        match mem::replace(&mut *self.state(), State::Done) {
            State::Ready(sink) => Some(sink),
            State::Calling | State::Done => None,
        }
    }

    pub(crate) fn head(&self, status: u16, reason: String, headers: Vec<(String, String)>) {
        if let Some(mut sink) = self.lend() {
            sink.head(status, reason, headers);
            self.take_back(sink);
        }
    }

    pub(crate) fn chunk(&self, bytes: Vec<u8>) {
        if let Some(mut sink) = self.lend() {
            sink.chunk(bytes);
            self.take_back(sink);
        }
    }

    pub(crate) fn end(&self) {
        if let Some(sink) = self.finish() {
            sink.end();
        }
    }

    pub(crate) fn fail(&self, code: &str, message: String) {
        if let Some(sink) = self.finish() {
            sink.fail(code, message);
        }
    }

    /// Whether `other` is this same request's sink, not another's.
    pub(crate) fn is(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }

    /// Takes the sink away and drops it: nothing is told to it from now on.
    pub(crate) fn withdraw(&self) {
        let taken = mem::replace(&mut *self.state(), State::Done);
        drop(taken);
    }
}
