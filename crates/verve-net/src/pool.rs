//! The pools of connections, kept by one task that owns them all.
//!
//! A pool is keyed by scheme, host, port, route and credentials. A request that needs a
//! connection waits in its pool's queue, and takes the first connection that comes free, whether
//! a connect job brought it up or another request released it (late binding): no connect job is
//! made for a request, and a request never waits for one particular connection. A pool opens at
//! most [`NetConfig::max_per_pool`] connections and the process [`NetConfig::max_total`], and
//! gives up its oldest idle connection when a request needs the room.
//!
//! A connection a request holds is exclusive to it. HTTP/2 (step 4 of `docs/http.md`) changes
//! this: one connection per pool, shared by the requests on its streams, so that a pool's queue is
//! served by stream slots as well as by whole connections. `Idle` and `dispatch` are where it
//! goes.

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use tokio::runtime;
use tokio::sync::mpsc::{self, UnboundedReceiver, UnboundedSender};
use tokio::sync::oneshot;
use tokio::time::{Instant, sleep_until};

use crate::connect::Dialer;
use crate::failure::Failure;
use crate::service::NetConfig;
use crate::stream::Stream;
use crate::{Request, Route};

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
        let url = &request.url;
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
            route: request.route.clone(),
            credentials: request.credentials,
        })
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

type Reply = oneshot::Sender<Result<Connection, Failure>>;

enum Message {
    /// A request needs a connection. A `fresh` one must be a connection that has just come up,
    /// never one from the idle list: the retry of a request that a connection from it dropped.
    Acquire {
        key: Arc<PoolKey>,
        fresh: bool,
        reply: Reply,
    },
    /// A connection is free again.
    Release(Connection),
    /// A connect job is over.
    Connected {
        key: Arc<PoolKey>,
        outcome: Result<Connection, Failure>,
    },
    /// A slot was dropped: a connection closed, or a connect job ended.
    Freed,
}

/// What a request holds to ask the pools for connections.
#[derive(Clone)]
pub(crate) struct Handle {
    manager: UnboundedSender<Message>,
}

impl Handle {
    /// The first connection of `key`'s pool to come free; the failure of the connect job that
    /// was given this request's place when it failed.
    pub(crate) async fn acquire(
        &self,
        key: &Arc<PoolKey>,
        fresh: bool,
    ) -> Result<Connection, Failure> {
        let (reply, answer) = oneshot::channel();
        let message = Message::Acquire {
            key: Arc::clone(key),
            fresh,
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
}

/// Starts the task that owns the pools, on `runtime`.
pub(crate) fn spawn(runtime: &runtime::Handle, config: &NetConfig) -> Handle {
    let (sender, inbox) = mpsc::unbounded_channel();
    let manager = Manager {
        pools: HashMap::new(),
        total: Arc::default(),
        limits: Limits {
            per_pool: config.max_per_pool,
            total: config.max_total,
            idle_used: config.idle_used,
            idle_unused: config.idle_unused,
        },
        dialer: Arc::new(Dialer::new(config)),
        sender: sender.clone(),
    };
    runtime.spawn(manager.run(inbox));
    Handle { manager: sender }
}

#[derive(Clone, Copy)]
struct Limits {
    per_pool: usize,
    total: usize,
    idle_used: Duration,
    idle_unused: Duration,
}

struct Manager {
    pools: HashMap<Arc<PoolKey>, Pool>,
    /// The connections of every pool, open or opening.
    total: Arc<AtomicUsize>,
    limits: Limits,
    dialer: Arc<Dialer>,
    sender: UnboundedSender<Message>,
}

#[derive(Default)]
struct Pool {
    /// The connections open or opening, as their slots count them.
    count: Arc<AtomicUsize>,
    /// The connect jobs under way.
    connecting: usize,
    /// Oldest first.
    idle: Vec<Idle>,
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
    /// Gives the idle connections to the oldest waiters that can take them: not a retry, which
    /// takes only a connection that has just come up (`offer_new`), so that it cannot meet a
    /// second connection the server has closed.
    ///
    /// In a pool that can open no more connections (`full`), a retry that none of the connect
    /// jobs under way will reach also stops the waiters behind it: the idle connection they would
    /// take is left for `Manager::make_room` to close, and the connection opened in its place
    /// reaches the retry in its turn. Otherwise a steady queue would take every connection that
    /// comes free, and the retry would wait until one closed.
    fn dispatch(&mut self, full: bool) {
        let mut stopped = false;
        for waiter in std::mem::take(&mut self.waiters) {
            if waiter.reply.is_closed() {
                continue;
            }
            // The connect jobs under way go to the first waiters left in the queue.
            if waiter.fresh && full && self.waiters.len() >= self.connecting {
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
            if let Err(Ok(connection)) = waiter.reply.send(Ok(connection)) {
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
            match waiter.reply.send(Ok(connection)) {
                Ok(()) => return,
                Err(Ok(returned)) => connection = returned,
                // Only a connection was sent.
                Err(Err(_)) => return,
            }
        }
        self.idle.push(Idle::new(connection));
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
                        self.expire();
                        continue;
                    }
                },
                None => inbox.recv().await,
            };
            let Some(message) = message else { return };
            match message {
                Message::Acquire { key, fresh, reply } => self.acquire(&key, fresh, reply),
                Message::Release(connection) => self.keep(connection),
                Message::Connected { key, outcome } => self.connected(&key, outcome),
                Message::Freed => self.settle_all(),
            }
        }
    }

    fn acquire(&mut self, key: &Arc<PoolKey>, fresh: bool, reply: Reply) {
        let full = self.is_full(key);
        let pool = self.pools.entry(Arc::clone(key)).or_default();
        pool.waiters.push_back(Waiter { reply, fresh });
        pool.dispatch(full);
        self.settle(key);
    }

    fn keep(&mut self, connection: Connection) {
        let key = Arc::clone(connection.key());
        let full = self.is_full(&key);
        let Some(pool) = self.pools.get_mut(key.as_ref()) else {
            return;
        };
        pool.idle.push(Idle::new(connection));
        pool.dispatch(full);
        self.settle(&key);
        self.settle_when_full();
    }

    fn connected(&mut self, key: &Arc<PoolKey>, outcome: Result<Connection, Failure>) {
        let Some(pool) = self.pools.get_mut(key.as_ref()) else {
            return;
        };
        pool.connecting = pool.connecting.saturating_sub(1);
        match outcome {
            Ok(connection) => pool.offer_new(connection),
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

    fn wants_connection(&mut self, key: &PoolKey) -> bool {
        let Some(pool) = self.pools.get_mut(key) else {
            return false;
        };
        pool.waiters.retain(|waiter| !waiter.reply.is_closed());
        pool.waiters.len() > pool.connecting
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

    /// Closes the oldest idle connection, of the pool `only` or of any: whether there was one.
    fn evict(&mut self, only: Option<&PoolKey>) -> bool {
        let oldest = self
            .pools
            .iter()
            .filter(|(key, _)| only.is_none_or(|only| only == key.as_ref()))
            .filter_map(|(key, pool)| pool.idle.first().map(|idle| (idle.since, Arc::clone(key))))
            .min_by_key(|(since, _)| *since);
        let Some((_, key)) = oldest else {
            return false;
        };
        if let Some(pool) = self.pools.get_mut(&key) {
            drop(pool.idle.remove(0));
        }
        true
    }

    fn open(&mut self, key: &Arc<PoolKey>) {
        let Some(pool) = self.pools.get_mut(key.as_ref()) else {
            return;
        };
        pool.connecting += 1;
        let slot = Slot::take(key, &pool.count, &self.total, &self.sender);
        tokio::spawn(connect(
            Arc::clone(&self.dialer),
            Arc::clone(key),
            slot,
            self.sender.clone(),
        ));
    }

    /// Closes the idle connections that have gone unused for too long.
    fn expire(&mut self) {
        let (now, limits) = (Instant::now(), self.limits);
        for pool in self.pools.values_mut() {
            pool.idle.retain(|idle| idle.deadline(&limits) > now);
        }
    }

    fn next_deadline(&self) -> Option<Instant> {
        self.pools
            .values()
            .flat_map(|pool| &pool.idle)
            .map(|idle| idle.deadline(&self.limits))
            .min()
    }
}

/// A connect job: brings up a connection for `key`'s pool, for no request in particular, and
/// tells the manager how it went.
async fn connect(
    dialer: Arc<Dialer>,
    key: Arc<PoolKey>,
    slot: Slot,
    manager: UnboundedSender<Message>,
) {
    // A failed job keeps its slot until the manager has heard of it: the pool is not forgotten
    // while a job's end is on its way.
    let (outcome, spare) = match dialer.open(&key).await {
        Ok(stream) => (
            Ok(Connection {
                stream,
                used: false,
                reused: false,
                slot,
            }),
            None,
        ),
        Err(failure) => (Err(failure), Some(slot)),
    };
    // A service that has stopped has no pool to tell.
    let _ = manager.send(Message::Connected { key, outcome });
    drop(spare);
}
