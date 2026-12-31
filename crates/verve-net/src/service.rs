//! The service itself: a tokio runtime on threads of its own, the pools' task on it, and the
//! requests in flight by their ids, so that `pull` and `cancel` reach them from any thread.

use std::collections::HashMap;
use std::io;
use std::net::IpAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use tokio::runtime::{Builder, Handle, Runtime};
use tokio::sync::mpsc::{self, Sender, UnboundedSender};
use tokio::task::AbortHandle;

use crate::cache::{Cache, CacheConfig};
use crate::connect::Dialer;
use crate::guarded::Guarded;
use crate::pool::{self, Handle as Pools};
use crate::upgrade::{self, GuardedUpgrade, UpgradeRequest, UpgradeSink};
use crate::{Request, Sink, request};

/// Maps a host name to an address the system's resolver would not give, for the hosts the
/// embedder serves itself (`verve::mapped_host`); `None` leaves the name to the system.
pub type Resolve = Arc<dyn Fn(&str) -> Option<IpAddr> + Send + Sync>;

/// What the service is made with. `NetConfig::default()` is what a browser runs with.
#[derive(Clone)]
pub struct NetConfig {
    /// Where a host name goes before the system resolver is asked.
    pub resolve: Option<Resolve>,
    /// DER certificates trusted besides Mozilla's roots and the system's: for tests.
    pub extra_roots: Vec<Vec<u8>>,
    /// The most connections one pool opens or has opening: 6.
    pub max_per_pool: usize,
    /// The most connections the process opens or has opening: 256.
    pub max_total: usize,
    /// How long an idle connection that has served a request is kept: 300 s.
    pub idle_used: Duration,
    /// How long an idle connection that never has is kept: 10 s.
    pub idle_unused: Duration,
    /// How long each stage of a connection may take before it fails with `ETIMEDOUT`: the
    /// lookup, the connection to each of the name's addresses (a timed-out one passes to the
    /// next), and the proxy's tunnel with the TLS handshake: 30 s.
    pub connect_timeout: Duration,
    /// How long the other requests of a secure pool wait for its first connection, which may
    /// come up as an HTTP/2 session that carries them all, before they open their own: 300 ms,
    /// as Chromium throttles them. Not for an origin known to speak only HTTP/1.1.
    pub session_wait: Duration,
    /// The HTTP cache: 64 MB in memory, and no folder on disk.
    pub cache: CacheConfig,
    /// Optional per-thread allocator purge callback (e.g. `mi_collect(true)`) invoked on
    /// `verve-net` worker and blocking threads so freed HTTP cache buffers return to the OS.
    pub purge: Option<Arc<dyn Fn() + Send + Sync>>,
}

impl Default for NetConfig {
    fn default() -> Self {
        Self {
            resolve: None,
            extra_roots: Vec::new(),
            max_per_pool: 6,
            max_total: 256,
            idle_used: Duration::from_secs(300),
            idle_unused: Duration::from_secs(10),
            connect_timeout: Duration::from_secs(30),
            session_wait: Duration::from_millis(300),
            cache: CacheConfig::default(),
            purge: None,
        }
    }
}

/// The network service. One per process; every call returns without waiting for the network.
pub struct NetService {
    /// Kept to be shut down in `drop`, without waiting for the threads.
    runtime: Option<Runtime>,
    handle: Handle,
    dialer: Arc<Dialer>,
    pools: Pools,
    cache: Arc<Cache>,
    jobs: Arc<Jobs>,
    upgrades: Arc<UpgradeJobs>,
}

type Jobs = Mutex<HashMap<u64, Job>>;
type UpgradeJobs = Mutex<HashMap<u64, UpgradeJob>>;

const UPGRADE_WRITE_QUEUE: usize = 64;

struct UpgradeJob {
    abort: AbortHandle,
    writes: Option<Sender<Vec<u8>>>,
    sink: GuardedUpgrade,
}

struct RegisteredUpgrade {
    upgrades: Arc<UpgradeJobs>,
    id: u64,
    sink: GuardedUpgrade,
}

impl Drop for RegisteredUpgrade {
    fn drop(&mut self) {
        let mut upgrades = self.upgrades.lock().unwrap_or_else(PoisonError::into_inner);
        if upgrades
            .get(&self.id)
            .is_some_and(|job| job.sink.is(&self.sink))
        {
            upgrades.remove(&self.id);
        }
    }
}

/// A request in flight, as `pull` and `cancel` reach it.
struct Job {
    abort: AbortHandle,
    pulls: UnboundedSender<()>,
    sink: Guarded,
}

/// Takes a request out of the table when its task ends: finished, cancelled or panicked. Only
/// its own entry: a later request given the same id after a `cancel` keeps its own.
struct Registered {
    jobs: Arc<Jobs>,
    id: u64,
    sink: Guarded,
}

impl Drop for Registered {
    fn drop(&mut self) {
        let mut jobs = lock(&self.jobs);
        if jobs
            .get(&self.id)
            .is_some_and(|job| job.sink.is(&self.sink))
        {
            jobs.remove(&self.id);
        }
    }
}

fn lock(jobs: &Jobs) -> MutexGuard<'_, HashMap<u64, Job>> {
    jobs.lock().unwrap_or_else(PoisonError::into_inner)
}

impl NetService {
    /// Starts the service: a runtime of two workers, `verve-net-0` and `verve-net-1`, and the
    /// task that keeps its pools.
    pub fn new(config: NetConfig) -> io::Result<Self> {
        Self::new_with_memory_only_vary(config, &[])
    }

    /// Keeps responses varying on the named request headers in memory only. A disk entry
    /// would otherwise contain the original header values used to match later requests.
    pub fn new_with_memory_only_vary(
        config: NetConfig,
        fields: &'static [&'static str],
    ) -> io::Result<Self> {
        static THREADS: AtomicUsize = AtomicUsize::new(0);
        let runtime = Builder::new_multi_thread()
            .worker_threads(2)
            .max_blocking_threads(2)
            .thread_keep_alive(Duration::from_secs(5))
            .thread_name_fn(|| format!("verve-net-{}", THREADS.fetch_add(1, Ordering::Relaxed)))
            .enable_all()
            .build()?;
        let handle = runtime.handle().clone();
        let dialer = Arc::new(Dialer::new(&config));
        let pools = pool::spawn(&handle, &config, Arc::clone(&dialer));
        Ok(Self {
            runtime: Some(runtime),
            handle,
            dialer,
            pools,
            cache: Arc::new(Cache::new(&config.cache, config.purge, fields)),
            jobs: Arc::default(),
            upgrades: Arc::default(),
        })
    }

    /// Speculatively warms one TCP + TLS/HTTP2 connection for `url` into the connection pool so
    /// the initial page navigation can reuse it immediately instead of serializing behind window
    /// and JS realm startup. Unused warmed connections expire automatically after `idle_unused`.
    pub fn preconnect(&self, url: &url::Url, route: crate::Route, credentials: bool) {
        if let Ok(key) = pool::PoolKey::for_url(url, route, credentials) {
            self.pools.preconnect(key);
        }
    }

    /// Forgets every stored response, of all partitions, in memory and on disk. It waits for the
    /// disk, so call it off the threads that must not. A response on its way is still stored.
    pub fn clear_cache(&self) -> io::Result<()> {
        self.cache.clear()
    }

    /// Sends `request` and answers `sink`. The first 512 KB of the body reach the sink as they are
    /// read, the rest a chunk for each [`NetService::pull`].
    pub fn start(&self, request: Request, sink: Box<dyn Sink>) {
        self.start_with_class(request, sink, crate::RequestClass::Other);
    }

    /// Like [`Self::start`], with a hint for opening the first batch of HTTP/2 streams.
    pub fn start_with_class(
        &self,
        request: Request,
        sink: Box<dyn Sink>,
        class: crate::RequestClass,
    ) {
        let id = request.id;
        let (pulls, credit) = mpsc::unbounded_channel();
        let sink = Guarded::new(sink);
        let registered = Registered {
            jobs: Arc::clone(&self.jobs),
            id,
            sink: sink.clone(),
        };
        let pools = self
            .pools
            .for_request(if request.method == "GET" && request.body.is_none() {
                class
            } else {
                crate::RequestClass::Other
            });
        let cache = Arc::clone(&self.cache);
        let task_sink = sink.clone();
        // The task's end takes the entry out; holding the table until it is in keeps a task that
        // ends at once from finding the table without it.
        let mut jobs = lock(&self.jobs);
        let task = self.handle.spawn(async move {
            request::run(pools, cache, request, task_sink, credit).await;
            drop(registered);
        });
        jobs.insert(
            id,
            Job {
                abort: task.abort_handle(),
                pulls,
                sink,
            },
        );
    }

    /// The reader of request `id`'s body wants one more chunk: past the first 512 KB, which come
    /// unasked, one chunk of at most 64 KB comes for each pull. A pull counts whenever it comes,
    /// before the head too.
    pub fn pull(&self, id: u64) {
        if let Some(job) = lock(&self.jobs).get(&id) {
            // A request that has finished has no one left to pull for.
            let _ = job.pulls.send(());
        }
    }

    /// Nobody wants request `id` any more: it stops, its sink is dropped and not called again
    /// (a call that is running when `cancel` is called finishes; none starts after `cancel`
    /// returns), and a connection whose body was not finished is closed.
    pub fn cancel(&self, id: u64) {
        let job = lock(&self.jobs).remove(&id);
        if let Some(job) = job {
            // The sink goes first. The task stops only when it next yields, and may be running on
            // a worker now; it must not tell the sink what it finds, nor that its pulls are gone
            // (`job.pulls` is dropped below).
            job.sink.withdraw();
            job.abort.abort();
        }
    }

    /// Opens a dedicated HTTP/1.1 `Upgrade` stream (such as a WebSocket) on the service runtime.
    pub fn open_upgrade(&self, request: UpgradeRequest, sink: Box<dyn UpgradeSink>) {
        let id = request.id;
        let (tx, rx) = mpsc::channel(UPGRADE_WRITE_QUEUE);
        let sink = GuardedUpgrade::new(sink);
        let registered = RegisteredUpgrade {
            upgrades: Arc::clone(&self.upgrades),
            id,
            sink: sink.clone(),
        };
        let dialer = Arc::clone(&self.dialer);
        let task_sink = sink.clone();
        let mut upgrades = self.upgrades.lock().unwrap_or_else(PoisonError::into_inner);
        let task = self.handle.spawn(async move {
            upgrade::run(dialer, request, task_sink, rx).await;
            drop(registered);
        });
        upgrades.insert(
            id,
            UpgradeJob {
                abort: task.abort_handle(),
                writes: Some(tx),
                sink,
            },
        );
    }

    /// Enqueues raw upgraded bytes to send on `id`. Returns `false` if `id` is closed or its
    /// bounded outbound queue is saturated.
    pub fn write_upgrade(&self, id: u64, bytes: Vec<u8>) -> bool {
        let tx = self
            .upgrades
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&id)
            .and_then(|job| job.writes.clone());
        let Some(tx) = tx else {
            return false;
        };
        tx.try_send(bytes).is_ok()
    }

    /// Half-closes the outbound side of upgrade stream `id` after flushing already-queued frames.
    pub fn close_upgrade(&self, id: u64) {
        if let Some(job) = self
            .upgrades
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get_mut(&id)
        {
            job.writes = None;
        }
    }

    /// Immediately aborts upgrade stream `id`, withdrawing its sink so no further callbacks start.
    pub fn cancel_upgrade(&self, id: u64) {
        let job = self
            .upgrades
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&id);
        if let Some(job) = job {
            job.sink.withdraw();
            job.abort.abort();
        }
    }
}

impl Drop for NetService {
    fn drop(&mut self) {
        if let Some(runtime) = self.runtime.take() {
            runtime.shutdown_background();
        }
    }
}
