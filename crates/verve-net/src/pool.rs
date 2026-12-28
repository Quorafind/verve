//! The pools of connections, kept by one task that owns them all.
//!
//! A pool is keyed by scheme, host, port, route and credentials. A request that needs a
//! connection waits in its pool's queue, and takes the first connection that comes free, whether
//! a connect job brought it up or another request released it (late binding): no connect job is
//! made for a request, and a request never waits for one particular connection. A pool opens at
//! most [`NetConfig::max_per_pool`] connections and the process [`NetConfig::max_total`], and
//! gives up its oldest idle connection when a request needs the room.
//!
//! An HTTP/1.1 connection a request holds is exclusive to it. A connection whose TLS handshake
//! chose HTTP/2 becomes the pool's session instead: every request of the pool takes a stream of it
//! ([`Lease::Shared`]), and the pool opens no other connection while it is usable. A connection that
//! comes up as HTTP/2 while the pool has a session is not needed and closes, and the pool's other
//! connect jobs stop. A secure pool whose origin is not known to speak only HTTP/1.1 opens one
//! connection first, and its other requests wait for it up to [`NetConfig::session_wait`] (300 ms,
//! as Chromium throttles them) before they open their own: it may come up as a session that
//! carries them all. For an unknown HTTPS origin through a proxy, each such interval admits
//! one more tunnel until a connection negotiates the protocol.

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use bytes::Bytes;
use h2::client::SendRequest;
use tokio::runtime;
use tokio::sync::mpsc::{self, UnboundedReceiver, UnboundedSender};
use tokio::sync::{oneshot, watch};
use tokio::task::AbortHandle;
use tokio::time::{Instant, sleep_until};

use crate::connect::Dialer;
use crate::failure::Failure;
use crate::http2::{self, Session, State};
use crate::service::NetConfig;
use crate::stream::Stream;
use crate::{Request, RequestClass, Route};

/// What makes two requests share connections.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct PoolKey {
    pub secure: bool,
    /// As a URL writes it: an IPv6 address in brackets.
    pub host: String,
    pub port: u16,
    pub route: Route,
    pub credentials: bool,
}

impl PoolKey {
    /// The pool `request` belongs to; a failure for a URL that is not `http:` or `https:`.
    pub(crate) fn of(request: &Request) -> Result<Self, Failure> {
        Self::for_url(&request.url, request.route.clone(), request.credentials)
    }

    /// The pool for `url`, `route`, and `credentials`; fails for schemes other than `http`/`https`.
    pub(crate) fn for_url(
        url: &url::Url,
        route: Route,
        credentials: bool,
    ) -> Result<Self, Failure> {
        let secure = match url.scheme() {
            "https" => true,
            "http" => false,
            other => {
                return Err(Failure::new(
                    "ERR_INVALID_PROTOCOL",
                    format!(
                        "Protocol \"{other}:\" not supported. Expected \"http:\" or \"https:\""
                    ),
                ));
            }
        };
        let host = url
            .host_str()
            .filter(|host| !host.is_empty())
            .ok_or_else(|| Failure::new("ERR_INVALID_URL", format!("Invalid URL: {url}")))?;
        Ok(Self {
            secure,
            host: host.to_owned(),
            port: url.port().unwrap_or(if secure { 443 } else { 80 }),
            route,
            credentials,
        })
    }

    /// The server the pool's connections go to, which speaks the same protocols whatever the
    /// route and credentials.
    fn origin(&self) -> (String, u16) {
        (self.host.clone(), self.port)
    }
}

/// What a request is given to send itself on.
pub(crate) enum Lease {
    /// An HTTP/1.1 connection, the request's alone until it gives it back.
    Exclusive(Connection),
    /// The pool's HTTP/2 session, shared with the other requests on it.
    Shared(Shared),
}

/// A request's lease of an HTTP/2 session. Dropping it when the request is done lets the session
/// idle once no request holds one.
pub(crate) struct Shared {
    pub sender: SendRequest<Bytes>,
    pub state: Arc<State>,
    /// Whether the session had carried a request before: one lost on it may be sent again.
    pub reused: bool,
    opening: Option<Opening>,
    manager: UnboundedSender<Message>,
}

// 只协调同一连接刚建立时的首批 HEADERS。最后一份样式发出或被取消
// 即释放整批，不等待响应、下载或脚本执行，也不阻塞连接池的管理任务。
enum Opening {
    Style(watch::Sender<()>),
    Asset(watch::Receiver<()>),
}

impl Shared {
    fn of(session: &Session, manager: &UnboundedSender<Message>, opening: Option<Opening>) -> Self {
        Self {
            sender: session.sender.clone(),
            state: Arc::clone(&session.state),
            reused: session.state.begin(),
            opening,
            manager: manager.clone(),
        }
    }

    pub(crate) async fn before_headers(&mut self) -> Option<watch::Sender<()>> {
        match self.opening.take() {
            Some(Opening::Style(sent)) => Some(sent),
            Some(Opening::Asset(mut styles)) => {
                let _ = styles.changed().await;
                None
            }
            None => None,
        }
    }
}

impl Drop for Shared {
    fn drop(&mut self) {
        if self.state.end() {
            // The manager times the session's idling from now. A service that has stopped has
            // nothing to time.
            let _ = self.manager.send(Message::Quiet);
        }
    }
}

/// A connection, held by the request that is using it or kept idle by its pool.
pub(crate) struct Connection {
    pub stream: Stream,
    /// Whether a request has been answered on it: how long it may idle.
    pub used: bool,
    /// Whether it came from the pool's idle list: the server may have closed it since, which a
    /// request that finds it so (it is lost before any answer) may retry once, on a connection
    /// that has just come up. That includes a connection that never carried a request: it may
    /// have idled for 10 s. A connection handed over as it came up is not reused.
    pub reused: bool,
    slot: Slot,
}

impl Connection {
    fn key(&self) -> &Arc<PoolKey> {
        &self.slot.key
    }
}

/// One of the connections a pool may have: held by the connect job that is bringing one up, then
/// by the connection. When it is dropped the room is the pool's again, at once, and the manager
/// is told to see who is waiting for it.
struct Slot {
    key: Arc<PoolKey>,
    pool: Arc<AtomicUsize>,
    total: Arc<AtomicUsize>,
    manager: UnboundedSender<Message>,
}

impl Slot {
    fn take(
        key: &Arc<PoolKey>,
        pool: &Arc<AtomicUsize>,
        total: &Arc<AtomicUsize>,
        manager: &UnboundedSender<Message>,
    ) -> Self {
        pool.fetch_add(1, Ordering::Relaxed);
        total.fetch_add(1, Ordering::Relaxed);
        Self {
            key: Arc::clone(key),
            pool: Arc::clone(pool),
            total: Arc::clone(total),
            manager: manager.clone(),
        }
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        self.pool.fetch_sub(1, Ordering::Relaxed);
        self.total.fetch_sub(1, Ordering::Relaxed);
        // A service that has stopped has no one to tell.
        let _ = self.manager.send(Message::Freed);
    }
}

type Reply = oneshot::Sender<Result<Lease, Failure>>;

/// What a connect job brought up.
enum Opened {
    Http1(Connection),
    Http2(Session),
}

enum Message {
    /// A request needs a connection. A `fresh` one must be a connection that has just come up,
    /// never one from the idle list: the retry of a request that a connection from it dropped.
    Acquire {
        key: Arc<PoolKey>,
        fresh: bool,
        class: RequestClass,
        reply: Reply,
    },
    /// Speculatively warms one connection/HTTP2 session for `key` if none is open or opening.
    Preconnect(Arc<PoolKey>),
    /// A connection is free again.
    Release(Connection),
    /// A connect job is over.
    Connected {
        key: Arc<PoolKey>,
        job: u64,
        outcome: Result<Opened, Failure>,
    },
    /// A slot was dropped: a connection closed, or a connect job ended.
    Freed,
    /// A session's last request let go of it.
    Quiet,
}

/// What a request holds to ask the pools for connections.
#[derive(Clone)]
pub(crate) struct Handle {
    manager: UnboundedSender<Message>,
    class: RequestClass,
}

impl Handle {
    pub(crate) fn for_request(&self, class: RequestClass) -> Self {
        Self {
            manager: self.manager.clone(),
            class,
        }
    }

    /// The first connection of `key`'s pool to come free, or a stream of its session; the
    /// failure of the connect job that was given this request's place when it failed.
    pub(crate) async fn acquire(&self, key: &Arc<PoolKey>, fresh: bool) -> Result<Lease, Failure> {
        let (reply, answer) = oneshot::channel();
        let message = Message::Acquire {
            key: Arc::clone(key),
            fresh,
            class: self.class,
            reply,
        };
        if self.manager.send(message).is_err() {
            return Err(Failure::stopped());
        }
        answer.await.unwrap_or_else(|_| Err(Failure::stopped()))
    }

    /// Gives a connection back that can carry another request. Dropping one closes it.
    pub(crate) fn release(&self, connection: Connection) {
        // A service that has stopped drops the connection with the message.
        let _ = self.manager.send(Message::Release(connection));
    }

    /// Speculatively opens one connection (DNS + TCP + TLS/H2) into `key`'s pool if it has none.
    pub(crate) fn preconnect(&self, key: PoolKey) {
        let _ = self.manager.send(Message::Preconnect(Arc::new(key)));
    }
}

/// Starts the task that owns the pools, on `runtime`.
pub(crate) fn spawn(runtime: &runtime::Handle, config: &NetConfig) -> Handle {
    let (sender, inbox) = mpsc::unbounded_channel();
    let dialer = Arc::new(Dialer::new(config));
    dialer.prewarm_tls(runtime);
    let manager = Manager {
        pools: HashMap::new(),
        total: Arc::default(),
        limits: Limits {
            per_pool: config.max_per_pool,
            total: config.max_total,
            idle_used: config.idle_used,
            idle_unused: config.idle_unused,
            session_wait: config.session_wait,
        },
        dialer,
        sender: sender.clone(),
        protocols: HashMap::new(),
        jobs: 0,
    };
    runtime.spawn(manager.run(inbox));
    Handle {
        manager: sender,
        class: RequestClass::Other,
    }
}

#[derive(Clone, Copy)]
struct Limits {
    per_pool: usize,
    total: usize,
    idle_used: Duration,
    idle_unused: Duration,
    session_wait: Duration,
}

struct Manager {
    pools: HashMap<Arc<PoolKey>, Pool>,
    /// The connections of every pool, open or opening.
    total: Arc<AtomicUsize>,
    limits: Limits,
    dialer: Arc<Dialer>,
    sender: UnboundedSender<Message>,
    /// Whether each origin's last connection came up as HTTP/2 (`true`) or HTTP/1.1.
    protocols: HashMap<(String, u16), bool>,
    /// The connect jobs started, to name the next.
    jobs: u64,
}

#[derive(Default)]
struct Pool {
    /// The connections open or opening, as their slots count them.
    count: Arc<AtomicUsize>,
    /// The connect jobs under way, by number.
    connecting: HashMap<u64, AbortHandle>,
    /// Oldest first.
    idle: Vec<Idle>,
    /// The HTTP/2 session that takes the pool's requests; only one that is usable is kept.
    session: Option<Session>,
    /// Until when the pool's requests wait for the connection it is opening, which may come up as
    /// a session, before they open connections of their own.
    held_until: Option<Instant>,
    /// This pool started probing an unknown HTTPS origin through a proxy. Another pool for
    /// the same host can negotiate first without changing the pace of this probe.
    stagger_tunnels: bool,
    /// Oldest first.
    waiters: VecDeque<Waiter>,
}

struct Idle {
    connection: Connection,
    since: Instant,
}

struct Waiter {
    reply: Reply,
    fresh: bool,
    class: RequestClass,
}

impl Idle {
    fn new(connection: Connection) -> Self {
        Self {
            connection,
            since: Instant::now(),
        }
    }

    /// When the connection is closed for lack of use: 300 s after a request, 10 s when it never
    /// carried one, as Chromium keeps them.
    fn deadline(&self, limits: &Limits) -> Instant {
        let idle = if self.connection.used {
            limits.idle_used
        } else {
            limits.idle_unused
        };
        self.since + idle
    }
}

impl Pool {
    /// Forgets a session that takes no more requests: the requests on it hold it until they are
    /// done, and then it closes.
    fn prune(&mut self) {
        if self
            .session
            .as_ref()
            .is_some_and(|session| !session.state.is_usable())
        {
            self.session = None;
        }
    }

    /// Gives every waiter a stream of the session, if the pool has one; else the idle
    /// connections to the oldest waiters that can take them: not a retry, which
    /// takes only a connection that has just come up (`offer_new`), so that it cannot meet a
    /// second connection the server has closed.
    ///
    /// In a pool that can open no more connections (`full`), a retry that none of the connect
    /// jobs under way will reach also stops the waiters behind it: the idle connection they would
    /// take is left for `Manager::make_room` to close, and the connection opened in its place
    /// reaches the retry in its turn. Otherwise a steady queue would take every connection that
    /// comes free, and the retry would wait until one closed.
    fn dispatch(&mut self, full: bool, manager: &UnboundedSender<Message>) {
        self.prune();
        if let Some(session) = &self.session {
            let styles = (self.waiters.len() > 1
                && self
                    .waiters
                    .iter()
                    .any(|w| w.class == RequestClass::Stylesheet)
                && self.waiters.iter().any(|w| w.class == RequestClass::Asset))
            .then(|| watch::channel(()).0);
            for waiter in std::mem::take(&mut self.waiters) {
                if waiter.reply.is_closed() {
                    continue;
                }
                let opening = styles.as_ref().and_then(|batch| match waiter.class {
                    RequestClass::Stylesheet => Some(Opening::Style(batch.clone())),
                    RequestClass::Asset => Some(Opening::Asset(batch.subscribe())),
                    RequestClass::Other => None,
                });
                let lease = Lease::Shared(Shared::of(session, manager, opening));
                // A request that gave up since drops its lease with the reply.
                let _ = waiter.reply.send(Ok(lease));
            }
            return;
        }
        let mut stopped = false;
        for waiter in std::mem::take(&mut self.waiters) {
            if waiter.reply.is_closed() {
                continue;
            }
            // The connect jobs under way go to the first waiters left in the queue.
            if waiter.fresh && full && self.waiters.len() >= self.connecting.len() {
                stopped = true;
            }
            let taken = if waiter.fresh || stopped {
                None
            } else {
                self.take_idle()
            };
            let Some(connection) = taken else {
                self.waiters.push_back(waiter);
                continue;
            };
            // A request that gave up since leaves the connection to the next.
            if let Err(Ok(Lease::Exclusive(connection))) =
                waiter.reply.send(Ok(Lease::Exclusive(connection)))
            {
                self.idle.push(Idle::new(connection));
            }
        }
    }

    /// The most recently idle connection that the server has not hung up on, marked as one that
    /// came from the idle list.
    fn take_idle(&mut self) -> Option<Connection> {
        while let Some(mut idle) = self.idle.pop() {
            if idle.connection.stream.is_open() {
                idle.connection.reused = true;
                return Some(idle.connection);
            }
        }
        None
    }

    /// Gives a connection that has just come up to the oldest request still waiting, a retry or
    /// not: the pool made it for its queue. One that nobody waits for any more is kept idle.
    fn offer_new(&mut self, connection: Connection) {
        let mut connection = connection;
        while let Some(waiter) = self.waiters.pop_front() {
            match waiter.reply.send(Ok(Lease::Exclusive(connection))) {
                Ok(()) => return,
                Err(Ok(Lease::Exclusive(returned))) => connection = returned,
                // Only this connection was sent.
                Err(_) => return,
            }
        }
        self.idle.push(Idle::new(connection));
    }

    /// Takes a session that has just come up: it serves every waiter, and the pool's other
    /// connect jobs stop. One that comes up while the pool has a usable session is dropped, and
    /// its connection closes.
    fn install(&mut self, session: Session, manager: &UnboundedSender<Message>) {
        self.prune();
        if self.session.is_some() {
            return;
        }
        self.session = Some(session);
        for (_, job) in self.connecting.drain() {
            job.abort();
        }
        self.dispatch(false, manager);
    }

    /// When the pool's oldest idle connection or idle session began idling.
    fn oldest_idle(&self) -> Option<Instant> {
        let connection = self.idle.first().map(|idle| idle.since);
        let session = self
            .session
            .as_ref()
            .and_then(|session| session.state.quiet())
            .map(|(since, _)| since);
        connection.into_iter().chain(session).min()
    }

    /// Closes the pool's oldest idle connection or idle session.
    fn close_oldest_idle(&mut self) {
        let connection = self.idle.first().map(|idle| idle.since);
        let session = self
            .session
            .as_ref()
            .and_then(|session| session.state.quiet())
            .map(|(since, _)| since);
        match (connection, session) {
            (Some(connection), Some(session)) if session < connection => self.session = None,
            (Some(_), _) => drop(self.idle.remove(0)),
            (None, Some(_)) => self.session = None,
            (None, None) => {}
        }
    }

    /// Fails the oldest request still waiting: the connect job that was to serve it failed.
    fn fail_oldest(&mut self, failure: &Failure) {
        while let Some(waiter) = self.waiters.pop_front() {
            if waiter.reply.send(Err(failure.clone())).is_ok() {
                return;
            }
        }
    }
}

impl Manager {
    async fn run(mut self, mut inbox: UnboundedReceiver<Message>) {
        loop {
            let message = match self.next_deadline() {
                Some(at) => tokio::select! {
                    message = inbox.recv() => message,
                    () = sleep_until(at) => {
                        self.tick();
                        continue;
                    }
                },
                None => inbox.recv().await,
            };
            let Some(message) = message else { return };
            match message {
                Message::Acquire {
                    key,
                    fresh,
                    class,
                    reply,
                } => self.acquire(&key, fresh, class, reply),
                Message::Preconnect(key) => self.preconnect(&key),
                Message::Release(connection) => self.keep(connection),
                Message::Connected { key, job, outcome } => self.connected(&key, job, outcome),
                Message::Freed => self.settle_all(),
                // The loop times the session's idling from its next deadline.
                Message::Quiet => {}
            }
        }
    }

    fn acquire(&mut self, key: &Arc<PoolKey>, fresh: bool, class: RequestClass, reply: Reply) {
        let full = self.is_full(key);
        let pool = self.pools.entry(Arc::clone(key)).or_default();
        pool.waiters.push_back(Waiter {
            reply,
            fresh,
            class,
        });
        pool.dispatch(full, &self.sender);
        self.settle(key);
    }

    fn preconnect(&mut self, key: &Arc<PoolKey>) {
        let needs_open = {
            let pool = self.pools.entry(Arc::clone(key)).or_default();
            pool.prune();
            pool.session.is_none() && pool.idle.is_empty() && pool.connecting.is_empty()
        };
        if needs_open && self.make_room(key) {
            self.open(key);
        }
    }

    fn keep(&mut self, connection: Connection) {
        let key = Arc::clone(connection.key());
        let full = self.is_full(&key);
        let Some(pool) = self.pools.get_mut(key.as_ref()) else {
            return;
        };
        pool.idle.push(Idle::new(connection));
        pool.dispatch(full, &self.sender);
        self.settle(&key);
        self.settle_when_full();
    }

    fn connected(&mut self, key: &Arc<PoolKey>, job: u64, outcome: Result<Opened, Failure>) {
        let Some(pool) = self.pools.get_mut(key.as_ref()) else {
            return;
        };
        // A job stopped by a session that came up may have ended first: what it opened is used
        // or dropped all the same.
        pool.connecting.remove(&job);
        if pool.stagger_tunnels {
            // 握手成功即按协商结果调度。失败也释放本轮等待，让排队的请求及时补位。
            pool.held_until = None;
            pool.stagger_tunnels = outcome.is_err() && !pool.connecting.is_empty();
        }
        match outcome {
            Ok(Opened::Http1(connection)) => {
                self.protocols.insert(key.origin(), false);
                pool.held_until = None;
                pool.offer_new(connection);
            }
            Ok(Opened::Http2(session)) => {
                self.protocols.insert(key.origin(), true);
                pool.install(session, &self.sender);
            }
            Err(failure) => pool.fail_oldest(&failure),
        }
        self.settle(key);
        self.settle_when_full();
    }

    /// Starts connect jobs for the requests that wait with none under way for them, while the
    /// limits allow.
    fn settle(&mut self, key: &Arc<PoolKey>) {
        while self.wants_connection(key) {
            if !self.make_room(key) {
                return;
            }
            self.open(key);
        }
    }

    /// Settles every pool with requests waiting, after a connection closed: its room may be what
    /// they wait for. Pools with nothing left in them are forgotten.
    fn settle_all(&mut self) {
        for pool in self.pools.values_mut() {
            pool.prune();
        }
        let waiting: Vec<_> = self
            .pools
            .iter()
            .filter(|(_, pool)| !pool.waiters.is_empty())
            .map(|(key, _)| Arc::clone(key))
            .collect();
        for key in &waiting {
            self.settle(key);
        }
        self.pools
            .retain(|_, pool| pool.count.load(Ordering::Relaxed) > 0 || !pool.waiters.is_empty());
    }

    /// Settles every pool with requests waiting when the process is at its limit: a connection
    /// that has just become idle is room for the pools that wait on the process's limit, and
    /// nothing else tells them, since no connection has closed. Below the limit no pool waits
    /// for room, only for its own connections.
    fn settle_when_full(&mut self) {
        if self.total.load(Ordering::Relaxed) >= self.limits.total {
            self.settle_all();
        }
    }

    /// Whether `key`'s pool can open a connection only by closing one: it is at its own limit, or
    /// the process is at its own.
    fn is_full(&self, key: &PoolKey) -> bool {
        let count = self
            .pools
            .get(key)
            .map_or(0, |pool| pool.count.load(Ordering::Relaxed));
        count >= self.limits.per_pool || self.total.load(Ordering::Relaxed) >= self.limits.total
    }

    /// Whether `key`'s pool has requests waiting that no connect job under way is for. A pool
    /// with a usable session needs no connection, and one that is held waits for the connection
    /// it is opening.
    fn wants_connection(&mut self, key: &PoolKey) -> bool {
        let Some(pool) = self.pools.get_mut(key) else {
            return false;
        };
        pool.prune();
        pool.waiters.retain(|waiter| !waiter.reply.is_closed());
        if pool.waiters.is_empty() || pool.session.is_some() {
            return false;
        }
        if !pool.connecting.is_empty()
            && pool.held_until.is_some_and(|until| Instant::now() < until)
            && (pool.stagger_tunnels
                || (key.secure && self.protocols.get(&key.origin()) != Some(&false)))
        {
            return false;
        }
        pool.waiters.len() > pool.connecting.len()
    }

    /// Whether the pool can have one more connection: a pool at its limit, or the process at its
    /// own, gives up its oldest idle connection for it.
    fn make_room(&mut self, key: &PoolKey) -> bool {
        let full = self
            .pools
            .get(key)
            .is_some_and(|pool| pool.count.load(Ordering::Relaxed) >= self.limits.per_pool);
        if full {
            return self.evict(Some(key));
        }
        self.total.load(Ordering::Relaxed) < self.limits.total || self.evict(None)
    }

    /// Closes the oldest idle connection or idle session, of the pool `only` or of any: whether
    /// there was one.
    fn evict(&mut self, only: Option<&PoolKey>) -> bool {
        let oldest = self
            .pools
            .iter()
            .filter(|(key, _)| only.is_none_or(|only| only == key.as_ref()))
            .filter_map(|(key, pool)| pool.oldest_idle().map(|since| (since, Arc::clone(key))))
            .min_by_key(|(since, _)| *since);
        let Some((_, key)) = oldest else {
            return false;
        };
        if let Some(pool) = self.pools.get_mut(&key) {
            pool.close_oldest_idle();
        }
        true
    }

    fn open(&mut self, key: &Arc<PoolKey>) {
        let Some(pool) = self.pools.get_mut(key.as_ref()) else {
            return;
        };
        let job = self.jobs;
        self.jobs += 1;
        if key.secure && !self.limits.session_wait.is_zero() {
            let hold = if pool.connecting.is_empty() {
                let protocol = self.protocols.get(&key.origin());
                pool.stagger_tunnels = protocol.is_none()
                    && matches!(key.route, Route::Proxy { .. })
                    && pool.idle.is_empty();
                protocol != Some(&false)
            } else {
                // 代理 CONNECT 和 TLS 可能跨过多个等待周期。每轮只放行一个备用隧道，
                // 复用连接池原有的到期调度，避免冷启动时一次占满所有连接槽。
                pool.stagger_tunnels
            };
            if hold {
                pool.held_until = Some(Instant::now() + self.limits.session_wait);
            }
        }
        let slot = Slot::take(key, &pool.count, &self.total, &self.sender);
        let task = tokio::spawn(connect(
            Arc::clone(&self.dialer),
            Arc::clone(key),
            job,
            slot,
            self.sender.clone(),
        ));
        pool.connecting.insert(job, task.abort_handle());
    }

    /// What a deadline brings: the pools whose wait for their first connection is over open
    /// connections of their own, and idle connections and sessions that have gone unused for too
    /// long close.
    fn tick(&mut self) {
        let now = Instant::now();
        let released: Vec<_> = self
            .pools
            .iter_mut()
            .filter(|(_, pool)| pool.held_until.is_some_and(|until| until <= now))
            .map(|(key, pool)| {
                pool.held_until = None;
                Arc::clone(key)
            })
            .collect();
        for key in &released {
            self.settle(key);
        }
        self.expire();
    }

    /// Closes the idle connections and sessions that have gone unused for too long.
    fn expire(&mut self) {
        let (now, limits) = (Instant::now(), self.limits);
        for pool in self.pools.values_mut() {
            pool.idle.retain(|idle| idle.deadline(&limits) > now);
            let expired = pool
                .session
                .as_ref()
                .and_then(|session| session_deadline(session, &limits))
                .is_some_and(|deadline| deadline <= now);
            if expired {
                pool.session = None;
            }
        }
    }

    fn next_deadline(&self) -> Option<Instant> {
        let connections = self
            .pools
            .values()
            .flat_map(|pool| &pool.idle)
            .map(|idle| idle.deadline(&self.limits));
        let sessions = self
            .pools
            .values()
            .filter_map(|pool| pool.session.as_ref())
            .filter_map(|session| session_deadline(session, &self.limits));
        let held = self.pools.values().filter_map(|pool| pool.held_until);
        connections.chain(sessions).chain(held).min()
    }
}

/// When an idle session is closed for lack of use, as an idle connection is: `None` while a
/// request holds it.
fn session_deadline(session: &Session, limits: &Limits) -> Option<Instant> {
    let (since, used) = session.state.quiet()?;
    let idle = if used {
        limits.idle_used
    } else {
        limits.idle_unused
    };
    Some(since + idle)
}

/// A connect job: brings up a connection for `key`'s pool, for no request in particular, and
/// tells the manager how it went.
/// A connection that chose HTTP/2 runs on a task of its own, which holds the slot until the
/// connection ends.
async fn connect(
    dialer: Arc<Dialer>,
    key: Arc<PoolKey>,
    job: u64,
    slot: Slot,
    manager: UnboundedSender<Message>,
) {
    // A failed job keeps its slot until the manager has heard of it: the pool is not forgotten
    // while a job's end is on its way.
    let (outcome, spare) = match dialer.open(&key).await {
        Ok(stream) if stream.is_h2() => match http2::handshake(stream).await {
            Ok(handshaken) => (Ok(Opened::Http2(handshaken.run(slot))), None),
            Err(failure) => (Err(failure), Some(slot)),
        },
        Ok(stream) => (
            Ok(Opened::Http1(Connection {
                stream,
                used: false,
                reused: false,
                slot,
            })),
            None,
        ),
        Err(failure) => (Err(failure), Some(slot)),
    };
    // A service that has stopped has no pool to tell.
    let _ = manager.send(Message::Connected { key, job, outcome });
    drop(spare);
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::{TcpListener, TcpStream};

    #[tokio::test]
    async fn cancelling_a_dispatched_style_lease_releases_waiting_assets() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let tcp = TcpStream::connect(listener.local_addr().expect("loopback address"))
            .await
            .expect("connect");
        let (_peer, _) = listener.accept().await.expect("accept");
        let session = http2::handshake(Stream::Plain(tcp))
            .await
            .expect("HTTP/2 preface")
            .run(());
        let (manager, _messages) = mpsc::unbounded_channel();
        let mut pool = Pool::default();
        let mut queue = |class| {
            let (reply, answer) = oneshot::channel();
            pool.waiters.push_back(Waiter {
                reply,
                fresh: false,
                class,
            });
            answer
        };
        let asset = queue(RequestClass::Asset);
        let cancelled = queue(RequestClass::Stylesheet);
        pool.install(session, &manager);
        let Lease::Shared(mut asset) = asset.await.expect("dispatch").expect("lease") else {
            panic!("expected an HTTP/2 lease");
        };
        // 已分发的租约仍在 oneshot 内。先确认资源确实被挡住，再模拟样式任务被取消。
        let waiting = asset.before_headers();
        tokio::pin!(waiting);
        tokio::select! {
            biased;
            _ = &mut waiting => panic!("asset bypassed the queued stylesheet"),
            () = tokio::task::yield_now() => {}
        }
        drop(cancelled);
        assert!(
            tokio::time::timeout(Duration::from_secs(2), waiting)
                .await
                .expect("cancelled style kept its ticket")
                .is_none()
        );
    }
}
