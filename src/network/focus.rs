//! A nested beat for one piece of work: what a synchronous `XMLHttpRequest` waits in, as a
//! browser's renderer waits for it with every other task of the page held back.
//!
//! [`Focus::begin`] marks where the realm's network ids and the hosts' tickets stand. From then
//! on [`Focus::wait`] delivers only what comes for the sockets, lookups and host answers made
//! after the mark. Everything else is held, in its order, and [`Focus::end`] puts it back for
//! the realm's next ordinary beat. The microtasks queued before the mark are set aside and put
//! back first. No timer, worker message or file operation runs while it waits; between beats it
//! sleeps until the reactor or a host's thread wakes the realm.

use std::collections::VecDeque;
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;
use web_time::Instant;

use boa_engine::Context;

#[cfg(any(feature = "native-http", feature = "node"))]
use super::reactor::{Event, Id};
use crate::browser_net::Inbound;

/// The longest sleep between two looks, should a wake go astray.
const NAP: Duration = Duration::from_millis(50);

/// A nested beat under way: see the module documentation. Every `begin` has its `end`.
pub struct Focus {
    /// The last network id made before it began.
    #[cfg(any(feature = "native-http", feature = "node"))]
    mark: Id,
    /// The last host ticket made before it began.
    ticket: u64,
    #[cfg(any(feature = "native-http", feature = "node"))]
    held: VecDeque<(Id, Event)>,
    heard: VecDeque<(u64, Inbound)>,
    aside: Option<crate::jobs::Aside>,
    /// The host's waker, which wakes the realm again once it ends.
    waker: Option<crate::Waker>,
    bell: Arc<Bell>,
    /// The host's network, told of the wait ([`crate::browser_net::BrowserNet::focus_begin`]).
    net: Option<std::rc::Rc<dyn crate::browser_net::BrowserNet>>,
}

/// What wakes a focus from its sleep.
#[derive(Default)]
struct Bell {
    rung: Mutex<bool>,
    ring: Condvar,
}

impl Bell {
    fn ring(&self) {
        if let Ok(mut rung) = self.rung.lock() {
            *rung = true;
            self.ring.notify_all();
        }
    }

    /// Sleeps until rung, or for `most`.
    fn sleep(&self, most: Duration) {
        let Ok(rung) = self.rung.lock() else {
            return;
        };
        if let Ok((mut rung, _)) = self.ring.wait_timeout_while(rung, most, |rung| !*rung) {
            *rung = false;
        }
    }
}

/// Whether a nested beat is under way in the realm of `cx`: its requests make the connections
/// they use, as the ones a pool keeps would never be heard.
pub(crate) fn focused(cx: &Context) -> bool {
    crate::shared(cx).network.borrow().focused > 0
}

impl Focus {
    /// Marks where the realm stands: what is made from now on is the focus's own.
    pub fn begin(cx: &mut Context) -> Self {
        let shared = crate::shared(cx);
        #[cfg(any(feature = "native-http", feature = "node"))]
        let mark = {
            let mut network = shared.network.borrow_mut();
            network.focused += 1;
            network.next
        };
        #[cfg(not(any(feature = "native-http", feature = "node")))]
        {
            shared.network.borrow_mut().focused += 1;
        }
        let ticket = crate::browser_net::fresh_id();
        let aside = Some(shared.jobs.set_aside());
        let bell = Arc::new(Bell::default());
        let rings = Arc::clone(&bell);
        let waker = shared.wake.replace(Some(Arc::new(move || rings.ring())));
        let net = shared.browser.borrow().net.clone();
        if let Some(net) = &net {
            net.focus_begin(ticket, cx);
        }
        Self {
            #[cfg(any(feature = "native-http", feature = "node"))]
            mark,
            ticket,
            #[cfg(any(feature = "native-http", feature = "node"))]
            held: VecDeque::new(),
            heard: VecDeque::new(),
            aside,
            waker,
            bell,
            net,
        }
    }

    /// Delivers the focus's own I/O and host answers, and the microtasks they queue, until
    /// `done` says so (`true`) or `deadline` passes (`false`).
    pub fn wait(
        &mut self,
        cx: &mut Context,
        deadline: Option<Instant>,
        mut done: impl FnMut(&mut Context) -> bool,
    ) -> bool {
        loop {
            let _ = cx.run_jobs();
            if done(cx) {
                return true;
            }
            if self.beat(cx) > 0 {
                continue;
            }
            let now = Instant::now();
            let most = match deadline {
                Some(deadline) if now >= deadline => return false,
                Some(deadline) => (deadline - now).min(NAP),
                None => NAP,
            };
            self.bell.sleep(most);
        }
    }

    /// One beat: what came for the focus is delivered, the rest is held.
    fn beat(&mut self, cx: &mut Context) -> usize {
        let mut count = self.net.as_ref().map_or(0, |net| net.focus_beat(cx));
        count += crate::browser_net::deliver_after(self.ticket, &mut self.heard, cx);
        #[cfg(any(feature = "native-http", feature = "node"))]
        for _ in 0..1024 {
            let Some((id, event)) = super::next_event(cx) else {
                break;
            };
            if id <= self.mark {
                self.held.push_back((id, event));
                continue;
            }
            super::deliver(id, event, cx);
            count += 1;
        }
        count
    }

    /// Puts back what was held and set aside, ahead of what came since, and wakes the host
    /// to deliver it.
    pub fn end(mut self, cx: &mut Context) {
        if let Some(net) = self.net.take() {
            net.focus_end(cx);
        }
        let shared = crate::shared(cx);
        if let Some(aside) = self.aside.take() {
            shared.jobs.put_back(aside);
        }
        #[cfg(any(feature = "native-http", feature = "node"))]
        {
            let mut network = shared.network.borrow_mut();
            let mut held = std::mem::take(&mut self.held);
            held.append(&mut network.revoked);
            network.revoked = held;
            network.focused = network.focused.saturating_sub(1);
        }
        #[cfg(not(any(feature = "native-http", feature = "node")))]
        {
            let mut network = shared.network.borrow_mut();
            network.focused = network.focused.saturating_sub(1);
        }
        crate::browser_net::put_back(std::mem::take(&mut self.heard), cx);
        shared.wake.replace(self.waker.take());
        shared.wake.wake();
    }
}
