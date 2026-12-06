//! What a page waiting in a synchronous `XMLHttpRequest` hears of its own requests.
//!
//! The page's thread runs no job while it waits ([`verve::Focus`]), and what the main process
//! says to a page is a job of its isolate. So while the page waits, the main process's answers to
//! the requests it made in the wait (a custom scheme's head, body and end, a `webRequest`
//! listener's verdict) skip the queue: [`Lane::divert`] keeps them here and wakes the page, whose
//! network takes them in its wait's beats ([`crate::renderer_net`]). Answers to anything asked
//! before the wait began go the usual way, so what one request hears keeps its order.

use std::sync::Mutex;

use super::lock;
use crate::msg::ToRenderer;

/// One page's lane, kept by its slot for the isolates it has.
#[derive(Default)]
pub(crate) struct Lane(Mutex<Open>);

#[derive(Default)]
struct Open {
    /// While the page waits: the last protocol call and the last `webRequest` ask made before
    /// the wait; what answers a later one is the wait's.
    marks: Option<(u64, u64)>,
    heard: Vec<ToRenderer>,
    wake: Option<verve::Waker>,
}

impl Lane {
    /// The page waits from now on: calls above `calls` and asks above `asks` are the wait's.
    pub(crate) fn open(&self, (calls, asks): (u64, u64), wake: verve::Waker) {
        let mut open = lock(&self.0);
        open.marks = Some((calls, asks));
        open.wake = Some(wake);
    }

    /// What the main process said for the wait since the last look.
    pub(crate) fn take(&self) -> Vec<ToRenderer> {
        std::mem::take(&mut lock(&self.0).heard)
    }

    /// The wait is over: answers what was said for it and not yet taken.
    pub(crate) fn close(&self) -> Vec<ToRenderer> {
        let mut open = lock(&self.0);
        open.marks = None;
        open.wake = None;
        std::mem::take(&mut open.heard)
    }

    /// Keeps `msg` for the wait under way when it answers a request of the wait, and wakes the
    /// page; gives it back otherwise.
    pub(crate) fn divert(&self, msg: ToRenderer) -> Option<ToRenderer> {
        let mut open = lock(&self.0);
        let Some((calls, asks)) = open.marks else {
            return Some(msg);
        };
        let ours = match &msg {
            ToRenderer::ProtocolHead { call, .. }
            | ToRenderer::ProtocolChunk { call, .. }
            | ToRenderer::ProtocolEnd { call, .. } => *call > calls,
            ToRenderer::WebRequestReply { call, .. } => *call > asks,
            _ => false,
        };
        if !ours {
            return Some(msg);
        }
        open.heard.push(msg);
        if let Some(wake) = &open.wake {
            wake();
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn chunk(call: u64) -> ToRenderer {
        ToRenderer::ProtocolChunk {
            call,
            bytes: vec![1],
        }
    }

    #[test]
    fn only_answers_to_the_waits_own_requests_are_kept_and_they_wake_the_page() {
        let lane = Lane::default();
        assert!(lane.divert(chunk(9)).is_some(), "no wait: nothing is kept");
        let woken = Arc::new(AtomicUsize::new(0));
        let count = Arc::clone(&woken);
        lane.open(
            (5, 2),
            Arc::new(move || {
                count.fetch_add(1, Ordering::SeqCst);
            }),
        );
        assert!(lane.divert(chunk(5)).is_some(), "asked before the wait");
        assert!(lane.divert(chunk(6)).is_none());
        let reply = ToRenderer::WebRequestReply {
            call: 3,
            reply: Default::default(),
        };
        assert!(lane.divert(reply).is_none());
        let ipc = ToRenderer::ConsoleError {
            message: "x".into(),
        };
        assert!(lane.divert(ipc).is_some(), "not a request's answer");
        assert_eq!(woken.load(Ordering::SeqCst), 2);
        assert_eq!(lane.take().len(), 2);
        assert!(lane.divert(chunk(7)).is_none());
        assert_eq!(lane.close().len(), 1);
        assert!(lane.divert(chunk(8)).is_some(), "the wait is over");
    }
}
