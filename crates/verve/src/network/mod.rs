//! Permissioned networking. The realm owns only queues and weak references; all system I/O
//! belongs to one lazy reactor and two DNS workers. A host beat never waits for either.
//!
//! Only a build with `native-http` (which `node` and `websocket` imply) carries that reactor:
//! without it there is no socket stack, no TLS and no DNS queryer, and `fetch` reaches the
//! network solely through the host's [`Transport`](crate::transport::Transport). What stays in
//! every build is what a transport needs — the host mappings ([`dns::map_host`]), the proxy
//! rules ([`proxy`]), CORS, the focus's [`crate::browser_net`] answers, and the permissions
//! every request is checked against.

pub(crate) mod cors;
pub(crate) mod dns;
#[cfg(any(feature = "native-http", feature = "node"))]
mod failure;
pub(crate) mod fetch;
pub(crate) mod focus;
#[cfg(any(feature = "native-http", feature = "node"))]
pub(crate) mod http;
#[cfg(any(feature = "native-http", feature = "node"))]
pub(crate) mod keep_alive;
pub(crate) mod proxy;
#[cfg(any(feature = "native-http", feature = "node"))]
pub(crate) mod reactor;
#[cfg(any(feature = "native-http", feature = "node"))]
pub(crate) mod tcp;
#[cfg(all(
    not(target_arch = "wasm32"),
    any(feature = "native-http", feature = "node")
))]
pub(crate) mod tls;
#[cfg(all(target_arch = "wasm32", any(feature = "native-http", feature = "node")))]
#[path = "tls_wasm.rs"]
pub(crate) mod tls;
#[cfg(any(feature = "native-http", feature = "node"))]
pub(crate) mod udp;
#[cfg(all(feature = "websocket", not(target_arch = "wasm32")))]
pub(crate) mod websocket;
#[cfg(all(feature = "websocket", target_arch = "wasm32"))]
#[path = "websocket_wasm.rs"]
pub(crate) mod websocket;

#[cfg(any(feature = "native-http", feature = "node"))]
use crate::native::{get, invoke};
use boa_engine::Context;
#[cfg(any(feature = "native-http", feature = "node"))]
use boa_engine::{JsObject, JsResult, JsValue, js_string};
#[cfg(any(feature = "native-http", feature = "node"))]
use reactor::{Command, Event, Id, Reactor};
#[cfg(any(feature = "native-http", feature = "node"))]
use std::collections::HashMap;

pub use crate::permission::Permissions;
pub use proxy::ProxyEnv;

/// An outbound rule matches both the host and port. An empty list grants no connections.
/// `host: None` matches every host; names match case-insensitively, without wildcard expansion.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NetworkRule {
    pub host: Option<String>,
    pub port: Option<u16>,
}

/// Listening and connecting are deliberately independent capabilities.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ListenPermission {
    #[default]
    Deny,
    Loopback,
    Any,
}

/// Nonblocking transport counters, intended for host observability and acceptance tests.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct NetworkDiagnostics {
    pub reactor_threads: usize,
    pub dns_threads: usize,
    pub open_sockets: usize,
    pub queued_read_bytes: usize,
}

#[derive(Default)]
pub(crate) struct State {
    /// What CORS preflights allowed this realm's pages, until it runs out.
    pub preflights: cors::PreflightCache,
    pub permissions: Permissions,
    /// The filesystem half of `permissions`, resolved for checking.
    pub grants: std::rc::Rc<crate::permission::Grants>,
    /// What the workers this realm starts are granted: nothing, unless the embedder says so.
    pub worker_permissions: Permissions,
    /// PEM certificates TLS clients trust besides the system's, as Node's
    /// `NODE_EXTRA_CA_CERTS` adds them: what `fetch` and a `tls.connect` without `ca` verify with.
    pub trusted: Vec<Vec<u8>>,
    /// The proxy `fetch`, `WebSocket` and the global agents go through, when the embedder set
    /// one (`NODE_USE_ENV_PROXY`); see [`proxy`].
    pub proxy: Option<proxy::Source>,
    proxy_config: std::cell::OnceCell<std::rc::Rc<proxy::Config>>,
    #[cfg(any(feature = "native-http", feature = "node"))]
    pub reactor: Option<Reactor>,
    #[cfg(any(feature = "native-http", feature = "node"))]
    pub next: Id,
    // WeakRef objects, not the sockets themselves. Dropping the realm closes the reactor.
    #[cfg(any(feature = "native-http", feature = "node"))]
    pub targets: HashMap<Id, JsObject>,
    #[cfg(any(feature = "native-http", feature = "node"))]
    pub dns: dns::State,
    #[cfg(any(feature = "native-http", feature = "node"))]
    pub revoked: std::collections::VecDeque<(Id, Event)>,
    /// How many nested beats ([`focus::Focus`]) are under way.
    pub focused: u32,
}

#[cfg(any(feature = "native-http", feature = "node"))]
pub(crate) fn id(target: &JsValue, cx: &mut Context) -> JsResult<Id> {
    Ok(get(target, "__networkId", cx)?.as_number().unwrap_or(0.) as Id)
}

#[cfg(any(feature = "native-http", feature = "node"))]
pub(crate) fn register(target: &JsObject, cx: &mut Context) -> JsResult<Id> {
    let weak_class = cx.global_object().get(js_string!("WeakRef"), cx)?;
    let weak = weak_class
        .as_object()
        .ok_or_else(|| crate::native::type_error("WeakRef"))?
        .construct(&[target.clone().into()], None, cx)?;
    let shared = crate::shared(cx);
    let mut state = shared.network.borrow_mut();
    if state.reactor.is_none() {
        state.reactor = Some(
            Reactor::new(
                state.permissions.clone(),
                configured_proxies(&state),
                shared.wake.clone(),
            )
            .map_err(|e| crate::native::type_error(e.to_string()))?,
        );
    }
    state.next += 1;
    let id = state.next;
    state.targets.insert(id, weak);
    drop(state);
    crate::native::hidden(target, js_string!("__networkId"), id as f64, cx)?;
    Ok(id)
}

impl State {
    fn proxy_config(&self) -> Option<&std::rc::Rc<proxy::Config>> {
        let env = self.proxy.as_ref()?.env()?;
        Some(
            self.proxy_config
                .get_or_init(|| std::rc::Rc::new(proxy::Config::parse(env))),
        )
    }
}

/// The proxies the embedder configured: reached without an outbound rule of their own.
pub(crate) fn configured_proxies(state: &State) -> Vec<(String, u16)> {
    state
        .proxy_config()
        .map(|config| config.endpoints())
        .unwrap_or_default()
}

/// Replace the realm's proxy source. Only an existing reactor needs the new endpoints now.
pub(crate) fn set_realm_proxy(cx: &Context, proxy: Option<proxy::Source>) {
    let state = crate::shared(cx);
    let mut net = state.network.borrow_mut();
    net.proxy = proxy;
    net.proxy_config.take();
    #[cfg(any(feature = "native-http", feature = "node"))]
    if let Some(reactor) = &net.reactor {
        reactor.send(reactor::Command::Proxies(configured_proxies(&net)));
    }
}

/// The realm's own proxy configuration, if the embedder set one.
pub(crate) fn proxy_config(cx: &Context) -> Option<std::rc::Rc<proxy::Config>> {
    crate::shared(cx).network.borrow().proxy_config().cloned()
}

/// The reactor's way in, for a thread that has to be able to wake it; `None` before any socket
/// has made it.
#[cfg(any(feature = "native-http", feature = "node"))]
pub(crate) fn sender(cx: &Context) -> Option<reactor::Sender> {
    crate::shared(cx)
        .network
        .borrow()
        .reactor
        .as_ref()
        .map(|reactor| reactor.sender.clone())
}

/// A resource that is gone: it no longer keeps the process waiting or hears events.
#[cfg(any(feature = "native-http", feature = "node"))]
pub(crate) fn forget(id: Id, cx: &Context) {
    crate::shared(cx).network.borrow_mut().targets.remove(&id);
}

#[cfg(any(feature = "native-http", feature = "node"))]
pub(crate) fn send(cx: &Context, cmd: Command) {
    if let Some(reactor) = &crate::shared(cx).network.borrow().reactor {
        reactor.send(cmd);
    }
}

pub(crate) fn diagnostics(cx: &Context) -> NetworkDiagnostics {
    #[cfg(not(any(feature = "native-http", feature = "node")))]
    {
        let _ = cx;
        return NetworkDiagnostics::default();
    }
    #[cfg(any(feature = "native-http", feature = "node"))]
    {
        use std::sync::atomic::Ordering::Relaxed;
        let shared = crate::shared(cx);
        let state = shared.network.borrow();
        let Some(reactor) = &state.reactor else {
            return NetworkDiagnostics::default();
        };
        let c = &reactor.counters;
        NetworkDiagnostics {
            reactor_threads: c.reactor_threads.load(Relaxed),
            dns_threads: c.dns_threads.load(Relaxed),
            open_sockets: c.open_sockets.load(Relaxed),
            queued_read_bytes: c.queued_read_bytes.load(Relaxed),
        }
    }
}

pub(crate) fn poll(cx: &mut Context, deadline: Option<web_time::Instant>) -> usize {
    #[allow(unused_mut)]
    let mut count = crate::browser_net::deliver(cx);
    // `fs` is Node's: a build without it hears only the host's answers and, with a socket
    // stack, the reactor.
    #[cfg(feature = "node")]
    {
        count += crate::fs::async_io::deliver(cx);
    }
    #[cfg(any(feature = "native-http", feature = "node"))]
    {
        let mut drained = false;
        // Bound a beat even when JS and I/O keep producing work.
        for _ in 0..1024 {
            if deadline.is_some_and(|d| web_time::Instant::now() >= d) {
                break;
            }
            let Some((id, event)) = next_event(cx) else {
                drained = true;
                break;
            };
            deliver(id, event, cx);
            count += 1;
        }
        // Left for a later beat: the wakes for it were spent on this one, so the host is woken
        // again rather than left asleep with I/O waiting.
        if !drained {
            crate::shared(cx).wake.wake();
        }
    }
    #[cfg(not(any(feature = "native-http", feature = "node")))]
    let _ = deadline;
    count
}

/// The next event to deliver: a revoked resource's, else the reactor's next.
#[cfg(any(feature = "native-http", feature = "node"))]
fn next_event(cx: &Context) -> Option<(Id, Event)> {
    let shared = crate::shared(cx);
    let mut state = shared.network.borrow_mut();
    if let Some(event) = state.revoked.pop_front() {
        return Some(event);
    }
    let reactor = state.reactor.as_mut()?;
    let event = reactor.events.try_recv().ok()?;
    let n = match &event.1 {
        Event::Data(bytes) | Event::Datagram(bytes, _) => bytes.len(),
        #[cfg(unix)]
        Event::DataWithFds(bytes, _) => bytes.len(),
        _ => 0,
    };
    reactor
        .counters
        .queued_read_bytes
        .fetch_sub(n, std::sync::atomic::Ordering::Relaxed);
    Some(event)
}

/// Hands `event` to the lookup, socket or child it is for, then runs the microtasks it queued.
#[cfg(any(feature = "native-http", feature = "node"))]
fn deliver(id: Id, event: Event, cx: &mut Context) {
    if let Event::Dns(result) = event {
        if let Err(e) = dns::deliver(id, result, cx) {
            crate::report(cx, &e);
        }
        let _ = cx.run_jobs();
        return;
    }
    let closed = matches!(event, Event::Closed);
    let weak = crate::shared(cx).network.borrow().targets.get(&id).cloned();
    let target = weak
        .and_then(|w| invoke(&w.into(), "deref", &[], cx).ok())
        .and_then(|v| v.as_object());
    if let Some(target) = target {
        let flagged = |name: &str, cx: &mut Context| {
            get(&target.clone().into(), name, cx).is_ok_and(|v| v.to_boolean())
        };
        let delivered = if flagged("__udp", cx) {
            udp::deliver(id, &target, event, cx)
        } else {
            // A child process is Node's: without it every other target is a socket's.
            #[cfg(feature = "node")]
            let delivered = if flagged("__child", cx) {
                crate::child_process::deliver(id, &target, event, cx)
            } else {
                tcp::deliver(id, &target, event, cx)
            };
            #[cfg(not(feature = "node"))]
            let delivered = tcp::deliver(id, &target, event, cx);
            delivered
        };
        if let Err(e) = delivered {
            crate::report(cx, &e);
        }
    } else {
        if !closed {
            send(cx, Command::Close(id));
        }
        crate::shared(cx).network.borrow_mut().targets.remove(&id);
    }
    let _ = cx.run_jobs();
}

/// Whether anything is waiting to be delivered without the reactor's say: revoked resources.
pub(crate) fn queued(cx: &Context) -> bool {
    #[cfg(any(feature = "native-http", feature = "node"))]
    {
        return !crate::shared(cx).network.borrow().revoked.is_empty();
    }
    #[cfg(not(any(feature = "native-http", feature = "node")))]
    {
        let _ = cx;
        false
    }
}

pub(crate) fn active(cx: &Context) -> bool {
    #[cfg(any(feature = "native-http", feature = "node"))]
    {
        let shared = crate::shared(cx);
        let state = shared.network.borrow();
        if !state.targets.is_empty() || !state.dns.pending.is_empty() || !state.revoked.is_empty() {
            return true;
        }
    }
    #[cfg(feature = "node")]
    let fs = crate::fs::async_io::active(cx);
    #[cfg(not(feature = "node"))]
    let fs = false;
    crate::browser_net::active(cx) || fs
}

/// `ref()` and `unref()` on a socket or server: whether it keeps a process waiting for it.
#[cfg(any(feature = "native-http", feature = "node"))]
pub(crate) fn set_ref(this: &JsValue, refed: bool, cx: &mut Context) -> JsResult<JsValue> {
    if let Some(target) = this.as_object() {
        crate::native::hidden(&target, js_string!("__unref"), !refed, cx)?;
    }
    Ok(this.clone())
}

/// Whether a socket, server or lookup that was not `unref()`ed is still open: what keeps a
/// process (`verve run`) from exiting.
pub(crate) fn keeps_alive(cx: &mut Context) -> bool {
    #[cfg(not(any(feature = "native-http", feature = "node")))]
    {
        let _ = cx;
        return false;
    }
    #[cfg(any(feature = "native-http", feature = "node"))]
    {
        let (targets, waiting) = {
            let shared = crate::shared(cx);
            let state = shared.network.borrow();
            (
                state.targets.values().cloned().collect::<Vec<_>>(),
                !state.dns.pending.is_empty() || !state.revoked.is_empty(),
            )
        };
        waiting
            || targets.into_iter().any(|weak| {
                match invoke(&weak.into(), "deref", &[], cx)
                    .ok()
                    .and_then(|v| v.as_object())
                {
                    Some(target) => {
                        !get(&target.into(), "__unref", cx).is_ok_and(|v| v.to_boolean())
                    }
                    None => false,
                }
            })
    }
}
