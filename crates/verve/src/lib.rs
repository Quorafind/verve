//! Verve: the Node-shaped environment a community plugin's `main.js` expects, on Boa.
//!
//! A plugin is a CommonJS module. It is handed `module`, `exports` and `require`, it reaches
//! for `setTimeout`, `setInterval`, `queueMicrotask`, `console` and `process`, and it `await`s.
//! Each of those is here as a native Rust function on [Boa], a JavaScript interpreter written in
//! Rust — there is no Node, no Electron, and no JavaScript written to stand in for either.
//!
//! What a module may `require` beyond its own files is whatever the host registered under that
//! name with [`Runtime::define_builtin`]: the Obsidian host registers `obsidian` there, as a
//! module object whose classes and functions are native too.
//!
//! The runtime does not keep time on its own. The host owns the clock and the loop: it asks
//! [`Runtime::next_due`] when the next timer is, and calls [`Runtime::run_due`] then — from a
//! window's frame, a test's fake clock, whatever drives it. Every entry into JavaScript ends by
//! running the microtasks it queued, so a promise a callback started settles before the host
//! looks again.
//!
//! A script can also be a program of its own: [`cli::main`] is `verve run`, which runs one as
//! `node` would, under the permission model ([`Permissions`]).
//!
//! [Boa]: https://boajs.dev

/// The Boa this runtime is built on, for a host defining natives of its own in it: the same
/// crates, at the same version, so the values it makes are this runtime's.
pub use boa_engine;
pub use boa_heap;

mod addon;
pub mod alloc_tag;
#[cfg(feature = "node")]
mod assert;
pub mod blob;
pub mod browser_net;
mod buffer;
#[cfg(all(feature = "node", not(target_arch = "wasm32")))]
mod child_process;
#[cfg(all(feature = "node", target_arch = "wasm32"))]
#[path = "child_process/wasm.rs"]
mod child_process;
#[cfg(feature = "node")]
mod cjs_exports;
#[cfg(feature = "node")]
pub mod cli;
#[cfg(feature = "node")]
mod cli_install;
pub mod clone;
#[cfg(feature = "code-cache")]
mod code_cache;
#[cfg_attr(not(feature = "code-cache"), path = "script_load.rs")]
mod code_cache_load;
#[cfg(feature = "code-cache")]
mod code_cache_mark;
#[cfg(feature = "code-cache")]
mod code_cache_memory;
#[cfg(feature = "code-cache")]
mod code_cache_pack;
#[cfg(feature = "code-cache")]
mod code_cache_stats;
#[cfg(feature = "code-cache")]
mod code_cache_sweep;
#[cfg(feature = "crypto-primitives")]
mod crypto;
/// AES-GCM and AES-CBC on bytes, for formats an embedder keeps compatible with Chromium's (`safeStorage`).
#[cfg(feature = "crypto-primitives")]
pub use crypto::primitives as crypto_primitives;
pub mod dom_events;
#[cfg(feature = "node")]
mod domain;
mod embed;
pub mod encoding;
mod esm;
mod esm_resolve;
pub mod events;
pub mod external_bytes;
pub use external_bytes::ExternalBytes;
mod fetch;
#[cfg(feature = "node")]
mod fs;
#[cfg(not(feature = "node"))]
mod fs {
    #[path = "source.rs"]
    pub(crate) mod sys;
}
mod globals;
#[cfg_attr(not(feature = "node"), path = "web_hooks.rs")]
mod hooks;
mod import_map;
#[cfg(feature = "indexeddb")]
mod indexeddb;
#[cfg(feature = "intl")]
mod intl;
pub mod isolate;
mod jobs;
pub mod js_profile;
pub mod messaging;
#[cfg(feature = "node")]
mod module_hooks;
mod modules;
pub mod native;
mod navigator;
mod network;
mod node;
#[cfg(feature = "node")]
mod node_url;
#[cfg(feature = "npm")]
pub mod npm;
pub mod origin;
#[cfg(feature = "node")]
mod os;
/// What macOS says of the machine and of this process, for a host that reports it too.
#[cfg(all(feature = "node", target_os = "macos"))]
pub use os::mac as machine;
mod package_json;
#[cfg(feature = "node")]
mod path;
mod permission;
#[cfg(feature = "node")]
mod process;
mod querystring;
pub use querystring::query_string;
#[cfg(feature = "node")]
mod readline;
#[cfg(feature = "node")]
mod report;
#[cfg(feature = "native-http")]
mod sockets;
#[cfg(feature = "sqlite")]
mod sqlite;
#[cfg(feature = "native-http")]
mod stream;
mod streams;
#[cfg(feature = "native-http")]
mod string_decoder;
mod timers;
pub use fetch::{
    fetch_cache_control, fetch_cross_origin_redirect, forbidden_request_header, xhr_body,
};
pub(crate) use timers::set_timer;
#[cfg(feature = "node")]
pub(crate) use timers::{has_ref_timers, ref_timer};
pub use timers::{set_timeout, set_timeout_as};
pub mod timing;
pub mod transport;
#[cfg(feature = "typescript")]
mod typescript;
mod uncaught;
pub use uncaught::{ErrorReporter, report, report_to_console, reporting};
mod url;
mod url_fast;
#[cfg(feature = "url-pattern")]
mod url_pattern;
mod util;
pub mod vfs;
#[cfg(feature = "node")]
mod vm;
#[cfg(feature = "wasm")]
mod wasm;
mod web;
#[cfg(feature = "web-worker")]
mod worker;
#[cfg(feature = "node")]
mod worker_threads;
mod world;
#[cfg(any(feature = "compression-streams", feature = "node"))]
mod zlib;

#[cfg(feature = "code-cache")]
pub use code_cache::CodeCacheStats;
pub use code_cache_load::classic_script;
#[cfg(feature = "code-cache")]
pub use code_cache_memory::CodeCacheMemory;

/// The user's own code cache secret: 32 random bytes in a file only they can read, outside any
/// cache directory (`%LOCALAPPDATA%\Verve\code-cache-secret` on Windows,
/// `$XDG_CONFIG_HOME/verve/code-cache-secret` or `~/.config/verve/code-cache-secret`
/// elsewhere), made the first time.
///
/// # Errors
///
/// If there is no such place, or the file or its folder is not private to the user, or the file
/// is not a secret.
#[cfg(feature = "code-cache")]
pub fn code_cache_user_secret() -> std::io::Result<[u8; 32]> {
    code_cache::user_secret().map(|(secret, _)| secret)
}
pub use embed::{
    ConsoleSink, DynamicModuleFetcher, FetchedWorkerScript, ModuleSource, NODE_GLOBALS, SourcePos,
    WorkerHost, WorkerScript, WorkerScriptKind, WorkerSetup, WorkerSource, inspect_value,
    set_world_modules,
};
pub use esm::{ImportBase, ModuleRules, is_parse_failure};
pub use import_map::{ImportMap, is_relative, url_like};
#[cfg(feature = "indexeddb")]
pub use indexeddb::IdbBackend;
pub use messaging::BroadcastRelay;
pub use navigator::{
    CHROME_VERSION, ELECTRON_VERSION, browser_identity_headers, default_languages,
    electron_user_agent, set_default_languages,
};
pub use network::dns::{map_host, mapped_host};
pub use network::focus::Focus;
pub use network::{ListenPermission, NetworkDiagnostics, NetworkRule, ProxyEnv};
pub use permission::{FsAccess, Permissions};
#[cfg(feature = "node")]
pub use process::{ExitBehavior, MODULES_VERSION, NODE_VERSION, ProcessInfo, UncaughtBehavior};
#[cfg(feature = "native-http")]
pub use sockets::status_text;
pub use world::{
    MAIN_WORLD, WorldId, caller_world, current_world, discard_world, in_realm, in_world,
    is_frame_world, live_worlds, make_frame_world, make_world, object_world, window_proxy_of,
    world_global, world_of_global, world_realm,
};

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashMap};
use std::path::Path;
#[cfg(any(feature = "code-cache", feature = "indexeddb"))]
use std::path::PathBuf;
use std::rc::Rc;

use boa_engine::{
    Context, JsError, JsNativeError, JsObject, JsResult, JsValue, Source,
    context::{ContextBuilder, snapshot::CompiledRealmSnapshot},
    job::PromiseJob,
    js_string,
};

thread_local! {
    /// The stack size of this thread, when whoever made it said; see [`set_thread_stack`].
    static THREAD_STACK: Cell<Option<usize>> = const { Cell::new(None) };
}

/// Pre-captures the canonical ECMAScript Realm snapshot once per process and warms the calling
/// thread's precompiled blueprint cache.
///
/// Subsequent [`Runtime::new`], [`Runtime::with_clock`], [`Runtime::create_world`], and
/// `vm.createContext` calls automatically restore their initial Realm from this blueprint instead
/// of re-running built-in initialization. Single-runtime CLI invocations need not call this.
pub fn warm_realm_snapshot() -> JsResult<()> {
    CompiledRealmSnapshot::warm_default_realm()
}

/// Says how big this thread's stack is, so a runtime made on it lets scripts use about half of
/// it before deep recursion stops with a `RangeError`. Call it first thing on a thread made with
/// `std::thread::Builder::stack_size`; workers and isolates do it themselves.
pub fn set_thread_stack(bytes: usize) {
    THREAD_STACK.with(|stack| stack.set(Some(bytes)));
}

/// What makes a module of a family the host defined; see [`Runtime::define_builtin_family`].
pub type ModuleMaker = fn(&mut Context, &str) -> JsResult<JsValue>;

/// The sink as the runtime keeps it: [`ConsoleSink`] is what an embedder hands over, and this
/// is the same function the realm holds, which a console line copies out to call.
pub(crate) type ConsoleSinkRc = Rc<dyn Fn(Level, &str, Option<&SourcePos>)>;

/// Milliseconds on the host's clock. Only differences between two readings mean anything.
pub type Millis = f64;

/// One line a module wrote to the console.
#[derive(Clone, Debug, PartialEq)]
pub struct ConsoleLine {
    pub level: Level,
    pub text: String,
}

/// The severity a console method gives a line.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Level {
    Log,
    Info,
    Warn,
    Error,
    Debug,
}

/// What a host is told with when work arrives for its realm from another thread — I/O the
/// network finished, a message a worker sent — so it can sleep until then instead of looking
/// every millisecond. See [`Runtime::set_waker`].
pub type Waker = std::sync::Arc<dyn Fn() + Send + Sync>;

/// The realm's waker, shared with the threads that wake it.
#[derive(Default)]
pub(crate) struct WakeSlot(std::sync::RwLock<Option<Waker>>);

impl WakeSlot {
    pub(crate) fn wake(&self) {
        if let Ok(waker) = self.0.read()
            && let Some(waker) = waker.as_ref()
        {
            waker();
        }
    }

    fn set(&self, waker: Option<Waker>) {
        self.replace(waker);
    }

    /// Puts `waker` in the slot, and answers the one it had.
    pub(crate) fn replace(&self, waker: Option<Waker>) -> Option<Waker> {
        match self.0.write() {
            Ok(mut slot) => std::mem::replace(&mut *slot, waker),
            Err(_) => None,
        }
    }

    pub(crate) fn is_set(&self) -> bool {
        self.0.read().is_ok_and(|slot| slot.is_some())
    }
}

/// What the runtime's native functions share, kept in the context's host data.
struct Shared {
    bindings: node::Bindings,
    clock: Box<dyn Fn() -> Millis>,
    next_timer: Cell<u32>,
    timers: RefCell<BTreeMap<u32, timers::Timer>>,
    builtins: RefCell<HashMap<String, JsValue>>,
    /// Families of built-in modules: every name starting with the prefix is made by the
    /// function, once, and kept with the rest.
    families: RefCell<Vec<(String, ModuleMaker)>>,
    /// Built-ins made the first time they are required, by the name each answers to.
    lazy: RefCell<HashMap<String, ModuleMaker>>,
    /// The lazy globals already made, by name: what a hook may mend without making one that
    /// nothing has read.
    lazy_values: RefCell<HashMap<String, JsValue>>,
    /// `require.cache`: the module object of every file run, by its path. A second `require`
    /// of the same file answers the same `module.exports`, as Node's cache does.
    #[cfg(feature = "node")]
    module_cache: JsObject,
    /// The URL-keyed ESM graph, shared by dynamic imports and require(esm).
    esm: Rc<esm::Loader>,
    /// The working folder `process.cwd()` answers and `process.chdir` changes.
    cwd: RefCell<String>,
    console: RefCell<Vec<ConsoleLine>>,
    /// Where console lines are pushed to as they are written, when the embedder asked for that
    /// instead of reading them back; see [`Runtime::set_console_sink`]. Held as an `Rc` so a
    /// line can copy it out before calling it: a sink that writes to this console again must not
    /// find the cell borrowed.
    console_sink: RefCell<Option<ConsoleSinkRc>>,
    /// 各 realm、Worker 和网络请求共享宿主选择的浏览器身份。
    navigator: RefCell<navigator::Identity>,
    /// `console.time`'s labels and when each was started; `console.count`'s counts.
    console_timers: RefCell<HashMap<String, Millis>>,
    console_counts: RefCell<HashMap<String, u64>>,
    /// How deep in `console.group` the next line is written.
    console_depth: std::cell::Cell<usize>,
    echo: bool,
    /// Process-unique identifier of this runtime isolate (for same- vs cross-isolate broadcast).
    isolate_id: u64,
    /// What each `URL.createObjectURL` address stands for: shared with this realm's workers.
    blobs: RefCell<blob::BlobStore>,
    /// Shared `BroadcastChannel` hub for this isolate, its frames, and the workers it spawns.
    broadcast: RefCell<messaging::BroadcastHub>,
    /// The workers this realm started.
    network: RefCell<network::State>,
    /// The host's say over `fetch`: see [`browser_net`].
    browser: RefCell<browser_net::State>,
    #[cfg(feature = "node")]
    fs_io: RefCell<fs::async_io::State>,
    #[cfg(feature = "web-worker")]
    workers: RefCell<Vec<worker::WorkerSlot>>,
    #[cfg(feature = "node")]
    node_workers: RefCell<Vec<worker_threads::NodeWorkerSlot>>,
    #[cfg(feature = "node")]
    node_worker_self: RefCell<Option<Rc<worker_threads::NodeWorkerSelf>>>,
    /// Whether `--expose-gc` is active in this realm (inherited by `worker_threads.Worker`).
    expose_gc: Cell<bool>,
    /// Microtask and `process.nextTick` scheduler shared with Boa's `JobExecutor`.
    jobs: Rc<jobs::Microtasks>,
    /// What the host says of the document and its origin, and how it fetches a worker's script.
    #[cfg(feature = "web-worker")]
    worker_host: RefCell<Option<WorkerHost>>,
    /// Optional per-world document URL resolver so iframes resolve `new Worker()` against their
    /// own document URL and origin instead of the top-level document's.
    #[cfg(feature = "web-worker")]
    worker_world_document: RefCell<Option<Rc<dyn Fn(WorldId) -> Option<::url::Url>>>>,
    /// What hears an uncaught error before the console: see [`Runtime::set_error_reporter`].
    error_reporter: Cell<Option<ErrorReporter>>,
    /// HTML's "in error reporting mode": an error the reporter's own listeners throw goes to the
    /// console only.
    reporting: Cell<bool>,
    /// Whether the workers this realm starts have Node: see [`Runtime::set_workers_node`].
    #[cfg(feature = "web-worker")]
    workers_node: std::cell::Cell<bool>,
    /// What the workers this realm starts are set up with: see [`Runtime::set_worker_setup`].
    #[cfg(feature = "web-worker")]
    worker_setup: Cell<Option<WorkerSetup>>,
    /// In a worker's own realm: its messages, coming and going.
    #[cfg(feature = "web-worker")]
    port: RefCell<Option<worker::Port>>,
    /// IndexedDB's databases, transactions and cursors.
    #[cfg(feature = "indexeddb")]
    idb: RefCell<indexeddb::IdbState>,
    /// WebAssembly's modules and instances.
    #[cfg(feature = "wasm")]
    wasm: RefCell<wasm::WasmState>,
    /// Native `.node` addons (N-API) loaded in this realm.
    #[cfg(feature = "napi")]
    addon: addon::AddonState,
    /// Who to wake when the network or a worker has something for this realm.
    wake: std::sync::Arc<WakeSlot>,
    /// Set when this realm is a process of its own (`verve run`): see `process::Profile`.
    #[cfg(feature = "node")]
    profile: RefCell<Option<Rc<process::Profile>>>,
    /// What this realm's `process` is, as its embedder described it: see [`ProcessInfo`].
    #[cfg(feature = "node")]
    process: RefCell<ProcessInfo>,
    /// The virtual filesystem this realm reads through: see [`vfs`].
    vfs: RefCell<vfs::Layers>,
    /// Where compiled modules are kept between runs, if anywhere: see `code_cache`.
    #[cfg(feature = "code-cache")]
    code_cache: RefCell<code_cache::Shared>,
    /// 即使 Worker 自身不启用缓存，也会继承这些访问拒绝规则。
    #[cfg(feature = "code-cache")]
    code_cache_protection: RefCell<code_cache::Protection>,
    /// `verve run`'s default folder before the cache has proved worth keeping: all it holds is what
    /// this run has loaded.
    #[cfg(feature = "code-cache")]
    code_cache_deferred: RefCell<Option<code_cache_mark::Deferred>>,
    /// The `Buffer` class the runtime made, which its own streams, files and network make
    /// buffers with whatever the global `Buffer` is later: see [`native::buffer_class`].
    buffer_class: RefCell<Option<JsObject>>,
    /// Cached `Buffer.prototype` paired with `buffer_class` for fast `Buffer` creation & checks.
    buffer_proto: RefCell<Option<JsObject>>,
    /// Shared no-op callback reused by `Writable.write` when no callback is passed (enables
    /// `afterWriteTickInfo` batching instead of allocating a fresh `nop` function per write).
    #[cfg(feature = "native-http")]
    stream_nop: RefCell<Option<JsObject>>,
    /// Cached built-in `PassThrough.prototype`, `PassThrough.prototype._transform`, and
    /// `Readable.prototype.push` so `PassThrough` writes can take the direct streaming fast path.
    #[cfg(feature = "native-http")]
    stream_pass_through_proto: RefCell<Option<JsObject>>,
    #[cfg(feature = "native-http")]
    stream_pass_through_transform: RefCell<Option<JsObject>>,
    #[cfg(feature = "native-http")]
    stream_readable_push: RefCell<Option<JsObject>>,
    /// Per-realm shape-slot inline cache for `PassThrough` fast-path state validation.
    #[cfg(feature = "native-http")]
    stream_pass_through_ic: RefCell<stream::PassThroughFastIc>,
    /// Per-realm shape-slot inline cache for `EventEmitter._events` lookup.
    events_fast_ic: RefCell<events::EventEmitterFastIc>,
    /// Cached `fs.Stats.prototype` to avoid repeated `node_module("fs")` lookups on `statSync`.
    #[cfg(feature = "node")]
    fs_stats_proto: RefCell<Option<JsObject>>,
    /// Cached `URL` and `URLSearchParams` constructors & prototypes so their constructors,
    /// `URL.parse`, and `URL.prototype.searchParams` stay plain `NativeFunctionPointer`s.
    url_class: RefCell<Option<JsObject>>,
    url_proto: RefCell<Option<JsObject>>,
    url_instance_shape: RefCell<Option<boa_engine::object::shape::Shape>>,
    url_params_class: RefCell<Option<JsObject>>,
    url_params_proto: RefCell<Option<JsObject>>,
    url_params_instance_shape: RefCell<Option<boa_engine::object::shape::Shape>>,
    /// Cached `{ read, written }` shared-shape template object for `TextEncoder.encodeInto`.
    encode_into_template: RefCell<Option<JsObject>>,
    /// Cached shared instance shapes for `node:crypto` `Hash` and `Hmac` objects.
    #[cfg(feature = "node")]
    crypto_hash_shape: RefCell<Option<boa_engine::object::shape::Shape>>,
    #[cfg(feature = "node")]
    crypto_hmac_shape: RefCell<Option<boa_engine::object::shape::Shape>>,
}

/// The runtime: one JavaScript realm, its module loader, its timers and its console.
pub struct Runtime {
    context: Context,
}

impl Default for Runtime {
    fn default() -> Self {
        Self::new()
    }
}

impl Runtime {
    /// Replace realm-local capabilities: the network (default denied), the filesystem and
    /// workers (default unrestricted, as embedders have always had them). A changed network
    /// policy closes existing sockets; filesystem grants apply to the next operation — files
    /// already open stay open, as Node's descriptors opened before do. Workers this realm starts
    /// from now on share its filesystem and worker grants (unless [`Runtime::set_workers_node`]
    /// says they have no Node, which leaves them no files); their network is
    /// [`Runtime::set_worker_permissions`]'s. Child process execution stays disabled.
    ///
    /// Filesystem grants are resolved when set — made absolute against the process's working
    /// directory, links followed — and every `fs` entry point and every module read from disk
    /// checks against them (but for the `file:` modules of a realm that resolves the web's way and
    /// may load local files: see [`Runtime::set_web_modules`]), failing with Node's `ERR_ACCESS_DENIED`. See [`FsAccess`].
    pub fn set_permissions(&mut self, permissions: Permissions) {
        let state = shared(&self.context);
        let mut net = state.network.borrow_mut();
        #[cfg(feature = "native-http")]
        if !net.permissions.same_network(&permissions) {
            net.reactor = None;
            let sockets = net.targets.keys().copied().collect::<Vec<_>>();
            let queries = net.dns.pending.keys().copied().collect::<Vec<_>>();
            net.revoked.extend(
                sockets
                    .into_iter()
                    .map(|id| (id, network::reactor::Event::Closed)),
            );
            net.revoked.extend(
                queries
                    .into_iter()
                    .map(|id| (id, network::reactor::Event::Dns(Err("EACCES".into())))),
            );
        }
        if net.permissions.fs_read != permissions.fs_read
            || net.permissions.fs_write != permissions.fs_write
        {
            net.grants = Rc::new(permission::Grants::of(&permissions));
            state.esm.clear_manifest_cache();
        }
        net.permissions = permissions;
    }

    /// The permissions in force now.
    pub fn permissions(&self) -> Permissions {
        shared(&self.context).network.borrow().permissions.clone()
    }

    /// The network the workers this realm starts from now on are granted. Workers are denied
    /// the network unless the embedder grants it here; a worker's own workers get the same.
    /// Their filesystem and worker grants are this realm's own (see
    /// [`Runtime::set_permissions`]), whatever this says: a worker reaches no file its page
    /// cannot.
    pub fn set_worker_permissions(&mut self, permissions: Permissions) {
        shared(&self.context)
            .network
            .borrow_mut()
            .worker_permissions = permissions;
    }

    /// Trusts the certificates in `pem` besides the system's, for `fetch`, `https` and
    /// `tls.connect` without a `ca` of their own — as Node's `NODE_EXTRA_CA_CERTS` does — here
    /// and in the workers started from now on. Answers how many certificates it read; a PEM
    /// with none is an error.
    #[cfg(feature = "native-http")]
    pub fn add_trusted_certificates(&mut self, pem: &[u8]) -> std::io::Result<usize> {
        let count = network::tls::certificates(pem)?.len();
        if count == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "no PEM certificate",
            ));
        }
        shared(&self.context)
            .network
            .borrow_mut()
            .trusted
            .push(pem.to_vec());
        Ok(count)
    }

    /// Routes `fetch`, `WebSocket` and the `http`/`https` global agents through a proxy, as Node
    /// 24 does when `NODE_USE_ENV_PROXY=1` (`verve run` sets it from its environment that way;
    /// [`ProxyEnv::from_process_env`] reads it for an embedder that wants the same). `None`
    /// connects directly again. Workers started from now on get the same proxy.
    ///
    /// Outbound permissions are checked against each request's target, never its proxy: the
    /// proxies named here need no [`NetworkRule`] of their own. Connections already open stay
    /// as they are. See the `proxy` module of `network` for what is proxied and how `NO_PROXY`
    /// matches.
    pub fn set_proxy_env(&mut self, proxy: Option<ProxyEnv>) {
        network::set_realm_proxy(&self.context, proxy.map(network::proxy::Source::Fixed));
    }

    /// Resolve the socket proxy on first use, once for this realm and its future workers.
    /// A transport that resolves its own routes does not need the socket configuration.
    /// Replaces any previous configuration. An existing reactor refreshes immediately.
    pub fn set_proxy_detector(&mut self, detect: fn() -> Option<ProxyEnv>) {
        network::set_realm_proxy(
            &self.context,
            Some(network::proxy::Source::detected_by(detect)),
        );
    }

    /// The configured proxy, resolving the detector on first read.
    pub fn proxy_env(&self) -> Option<ProxyEnv> {
        shared(&self.context)
            .network
            .borrow()
            .proxy
            .as_ref()?
            .env()
            .cloned()
    }

    /// Read counters without waiting for any network thread.
    pub fn network_diagnostics(&self) -> NetworkDiagnostics {
        network::diagnostics(&self.context)
    }

    /// Whether sources that can make progress outside this realm still need it to run.
    /// Local tasks and timers alone can be held without growing a cross-thread queue.
    pub fn has_background_freeze_blockers(&self) -> bool {
        let context = &self.context;
        #[cfg(feature = "web-worker")]
        if worker::alive(context) {
            return true;
        }
        #[cfg(feature = "node")]
        if worker_threads::alive(context) || worker_threads::has_pending(context) {
            return true;
        }
        network::active(context)
            || messaging::has_external_channels(context)
            || addon::has_active(context)
    }

    /// Deliver already queued I/O, without waiting for the reactor or resolver pool.
    pub fn run_network_until(&mut self, deadline: Option<web_time::Instant>) -> usize {
        network::poll(&mut self.context, deadline)
    }

    /// A runtime on the system's monotonic clock.
    pub fn new() -> Self {
        Self::with_bindings(node::DEFAULT)
    }

    /// 仅安装网页宿主，不提供 Node 全局、Node Worker 或本地模块。
    /// 网络与文件权限仍需由嵌入方按页面策略设置。
    pub fn new_web() -> Self {
        Self::with_bindings(node::WEB)
    }

    fn with_bindings(bindings: node::Bindings) -> Self {
        let start = web_time::Instant::now();
        Self::build(move || start.elapsed().as_secs_f64() * 1000., bindings)
    }

    /// A runtime on a clock of the host's choosing — a test's, which only moves when told to.
    pub fn with_clock(clock: impl Fn() -> Millis + 'static) -> Self {
        Self::build(clock, node::DEFAULT)
    }

    fn build(clock: impl Fn() -> Millis + 'static, bindings: node::Bindings) -> Self {
        let trace_init = globals::trace_init_enabled();
        let t_start = trace_init.then(web_time::Instant::now);
        let microtasks = Rc::new(jobs::Microtasks::default());
        let esm = Rc::new(esm::Loader::default());
        if bindings.process.is_none() {
            esm.set_web_only(true);
            esm.refuse_local(true);
        }
        let mut builder = ContextBuilder::new()
            .host_hooks(Rc::new(hooks::Hooks))
            .job_executor(microtasks.clone())
            .module_loader(esm.clone());
        let snapshot_blueprint = CompiledRealmSnapshot::try_default_realm()
            .ok()
            .flatten()
            .or_else(|| {
                let forced =
                    std::env::var_os("VERVE_SNAPSHOT").is_some_and(|v| !v.is_empty() && v != "0");
                forced
                    .then(|| CompiledRealmSnapshot::default_realm().ok())
                    .flatten()
            });
        if let Some(blueprint) = snapshot_blueprint {
            builder = builder.snapshot(blueprint);
        }
        let mut context = builder.build().expect("a Boa context builds");
        // 网页和它创建的 Worker 共用前端选择。Node 保持其原有的宿主语义。
        #[cfg(feature = "oxc-direct")]
        context.set_oxc_direct(bindings.process.is_none());
        let boa_us = t_start.map(|t| t.elapsed().as_micros());
        // Deep recursion through natives stops with a RangeError before the thread's stack
        // runs out: half of it, on a thread whose size is known (see `set_thread_stack`).
        if let Some(stack) = THREAD_STACK.with(Cell::get) {
            context
                .runtime_limits_mut()
                .set_native_stack_limit(stack / 2);
        }
        #[cfg(feature = "jit")]
        embed::jit_from_env(&mut context);
        // A whole test suite can run with a code cache: see the `code-cache-env` feature.
        #[cfg(feature = "code-cache-env")]
        let code_cache = std::env::var_os("VERVE_CODE_CACHE")
            .filter(|dir| !dir.is_empty())
            .and_then(|dir| {
                let (secret, file) = code_cache::user_secret().ok()?;
                code_cache::CodeCache::open(std::path::Path::new(&dir), secret, vec![file]).ok()
            })
            .map(Rc::new);
        #[cfg(all(feature = "code-cache", not(feature = "code-cache-env")))]
        let code_cache: code_cache::Shared = None;
        #[cfg(feature = "code-cache")]
        let code_cache_protection = code_cache
            .as_ref()
            .map(|cache| cache.protection())
            .unwrap_or_default();
        // Functions compile when first called, unless `VERVE_LAZY_COMPILE=0`.
        context.set_lazy_compile(!std::env::var("VERVE_LAZY_COMPILE").is_ok_and(|value| {
            matches!(
                value.trim().to_ascii_lowercase().as_str(),
                "0" | "off" | "false" | "no"
            )
        }));
        #[cfg(feature = "node")]
        let module_cache = JsObject::with_null_proto_in(context.heap_mut());
        context.insert_data(Rc::new(Shared {
            bindings,
            clock: Box::new(clock),
            next_timer: Cell::new(1),
            timers: RefCell::new(BTreeMap::new()),
            builtins: RefCell::new(HashMap::new()),
            families: RefCell::new(Vec::new()),
            #[cfg(feature = "node")]
            module_cache,
            esm,
            cwd: RefCell::new(
                std::env::current_dir()
                    .map(|dir| dir.to_string_lossy().into_owned())
                    .unwrap_or_else(|_| "/".into()),
            ),
            console: RefCell::new(Vec::new()),
            console_sink: RefCell::new(None),
            navigator: RefCell::default(),
            lazy: RefCell::new(HashMap::new()),
            lazy_values: RefCell::new(HashMap::new()),
            console_timers: RefCell::new(HashMap::new()),
            console_counts: RefCell::new(HashMap::new()),
            console_depth: std::cell::Cell::new(0),
            echo: std::env::var_os("VERVE_ECHO").is_some(),
            isolate_id: messaging::next_isolate_id(),
            blobs: RefCell::new(blob::BlobStore::default()),
            broadcast: RefCell::new(messaging::BroadcastHub::default()),
            network: RefCell::new(network::State::default()),
            browser: RefCell::default(),
            #[cfg(feature = "node")]
            fs_io: RefCell::default(),
            #[cfg(feature = "web-worker")]
            workers: RefCell::new(Vec::new()),
            #[cfg(feature = "node")]
            node_workers: RefCell::new(Vec::new()),
            #[cfg(feature = "node")]
            node_worker_self: RefCell::new(None),
            expose_gc: Cell::new(false),
            jobs: microtasks,
            #[cfg(feature = "web-worker")]
            worker_host: RefCell::new(None),
            #[cfg(feature = "web-worker")]
            worker_world_document: RefCell::new(None),
            error_reporter: Cell::new(None),
            reporting: Cell::new(false),
            #[cfg(feature = "web-worker")]
            workers_node: std::cell::Cell::new(bindings.process.is_some()),
            #[cfg(feature = "web-worker")]
            worker_setup: Cell::new(None),
            #[cfg(feature = "web-worker")]
            port: RefCell::new(None),
            #[cfg(feature = "indexeddb")]
            idb: RefCell::new(indexeddb::IdbState::default()),
            #[cfg(feature = "wasm")]
            wasm: RefCell::new(wasm::WasmState::default()),
            #[cfg(feature = "napi")]
            addon: addon::AddonState::default(),
            wake: std::sync::Arc::default(),
            #[cfg(feature = "node")]
            profile: RefCell::new(None),
            #[cfg(feature = "node")]
            process: RefCell::new(ProcessInfo::default()),
            vfs: RefCell::new(vfs::Layers::default()),
            #[cfg(feature = "code-cache")]
            code_cache: RefCell::new(code_cache),
            #[cfg(feature = "code-cache")]
            code_cache_protection: RefCell::new(code_cache_protection),
            #[cfg(feature = "code-cache")]
            code_cache_deferred: RefCell::default(),
            buffer_class: RefCell::default(),
            buffer_proto: RefCell::default(),
            #[cfg(feature = "native-http")]
            stream_nop: RefCell::default(),
            #[cfg(feature = "native-http")]
            stream_pass_through_proto: RefCell::default(),
            #[cfg(feature = "native-http")]
            stream_pass_through_transform: RefCell::default(),
            #[cfg(feature = "native-http")]
            stream_readable_push: RefCell::default(),
            #[cfg(feature = "native-http")]
            stream_pass_through_ic: RefCell::default(),
            events_fast_ic: RefCell::default(),
            #[cfg(feature = "node")]
            fs_stats_proto: RefCell::default(),
            url_class: RefCell::default(),
            url_proto: RefCell::default(),
            url_instance_shape: RefCell::default(),
            url_params_class: RefCell::default(),
            url_params_proto: RefCell::default(),
            url_params_instance_shape: RefCell::default(),
            encode_into_template: RefCell::default(),
            #[cfg(feature = "node")]
            crypto_hash_shape: RefCell::default(),
            #[cfg(feature = "node")]
            crypto_hmac_shape: RefCell::default(),
        }));
        let t_globals = trace_init.then(web_time::Instant::now);
        globals::install(&mut context).expect("the globals install");
        if let (Some(t0), Some(boa_us), Some(tg)) = (t_start, boa_us, t_globals) {
            eprintln!(
                "verve-init runtime boa_context_us={boa_us} globals_us={} total_us={}",
                tg.elapsed().as_micros(),
                t0.elapsed().as_micros()
            );
        }
        Self { context }
    }

    /// Compile each function's body when the function is first called (the default), or with
    /// the module or script that declares it. What runs is the same either way; lazily, the
    /// code a module carries but never calls is never compiled, which is most of a bundle's at
    /// startup. `VERVE_LAZY_COMPILE=0` (also `off`, `false`, `no`) starts a runtime eager. It
    /// applies to code loaded after the change.
    pub fn set_lazy_compile(&mut self, lazy: bool) {
        self.context.set_lazy_compile(lazy);
    }
}

#[cfg(feature = "code-cache")]
impl Runtime {
    /// Keeps the compiled code of the ES modules this runtime loads in `dir`, and reads it back
    /// in later runs instead of parsing and compiling the same source again. Off by default.
    /// Entries are signed with `secret`, and only an authentic entry for the very source text,
    /// build and global scope is read. `dir` is made private to the user if it is not there
    /// (owner-only on Windows, `0700` elsewhere), and refused unless the user owns it and no
    /// one else can write it; JavaScript this runtime and its workers run cannot read or write it.
    ///
    /// Whoever holds `secret` can make every module this runtime loads run code of their
    /// choosing: keep it where code less trusted than those modules cannot read it, never in
    /// `dir` (see `docs/startup.md`). [`code_cache_user_secret`] is the user's own, which
    /// `verve run --code-cache` uses.
    ///
    /// # Errors
    ///
    /// If `dir` cannot be made or is not private to the user.
    pub fn set_code_cache_dir_with_secret(
        &mut self,
        dir: &std::path::Path,
        secret: [u8; 32],
    ) -> std::io::Result<()> {
        self.set_code_cache(dir, secret, Vec::new())
    }

    fn set_code_cache(
        &mut self,
        dir: &std::path::Path,
        secret: [u8; 32],
        protected: Vec<PathBuf>,
    ) -> std::io::Result<()> {
        let cache = code_cache::CodeCache::open(dir, secret, protected)?;
        let state = shared(&self.context);
        *state.code_cache_protection.borrow_mut() = cache.protection();
        *state.code_cache.borrow_mut() = Some(Rc::new(cache));
        Ok(())
    }

    /// [`Runtime::set_code_cache_dir_with_secret`] with the user's own secret
    /// ([`code_cache_user_secret`]), which JavaScript this runtime runs cannot read either:
    /// what `verve run --code-cache` does.
    ///
    /// # Errors
    ///
    /// If `dir` cannot be made or is not private to the user, or the user's secret cannot be
    /// read, is not private to them or is not a secret.
    pub fn set_code_cache_dir_with_user_secret(
        &mut self,
        dir: &std::path::Path,
    ) -> std::io::Result<()> {
        let (secret, file) = code_cache::user_secret()?;
        self.set_code_cache(dir, secret, vec![file])
    }

    /// Stops keeping compiled code; what is compiled but not written yet is written first.
    pub fn disable_code_cache(&mut self) {
        *shared(&self.context).code_cache.borrow_mut() = None;
    }

    /// What the code cache has done since [`Runtime::set_code_cache_dir_with_secret`] set it:
    /// modules read
    /// back, compiled, refused and kept. `None` without one.
    pub fn code_cache_stats(&self) -> Option<CodeCacheStats> {
        code_cache::stats(&self.context)
    }

    /// What the code cache keeps in memory (the pack's index and the entries not written yet),
    /// for a host that reports its memory. `None` without a cache.
    pub fn code_cache_memory(&self) -> Option<CodeCacheMemory> {
        code_cache_memory::memory(&self.context)
    }

    /// Writes what the code cache has compiled to its directory now. It is written anyway
    /// once a burst of loading settles, when the process exits and when the runtime is
    /// dropped; a host about to be stopped without either can call this first.
    pub fn flush_code_cache(&mut self) {
        code_cache::flush_now(&mut self.context);
    }
}

impl Runtime {
    /// Whether functions are compiled when first called; see [`Runtime::set_lazy_compile`].
    pub fn lazy_compile(&self) -> bool {
        self.context.lazy_compile()
    }

    /// Whether hot functions run as native code. With the `jit` feature it is on unless
    /// `VERVE_JIT=0` (or `BOA_JIT=0`) is in the environment; without it, always off and this
    /// does nothing. Switched off, what was compiled stays unused: everything runs interpreted
    /// from the next call or loop iteration on.
    pub fn set_jit_enabled(&mut self, enabled: bool) {
        #[cfg(feature = "jit")]
        {
            self.context.jit_options_mut().enabled = enabled;
        }
        #[cfg(not(feature = "jit"))]
        let _ = enabled;
    }

    /// Whether hot functions run as native code; see [`Runtime::set_jit_enabled`].
    pub fn jit_enabled(&self) -> bool {
        #[cfg(feature = "jit")]
        {
            self.context.jit_options().enabled
        }
        #[cfg(not(feature = "jit"))]
        false
    }

    /// The JIT's options: how hot a function gets before it is compiled, and the limits on what
    /// is compiled.
    #[cfg(feature = "jit")]
    pub fn jit_options_mut(&mut self) -> &mut boa_engine::vm::JitOptions {
        self.context.jit_options_mut()
    }

    /// What the JIT has compiled and run so far.
    #[cfg(feature = "jit")]
    pub fn jit_stats(&self) -> boa_engine::vm::JitStats {
        self.context.jit_stats()
    }

    /// How much native stack a script may use before deep recursion becomes a `RangeError` —
    /// about half the stack of the thread it runs on. A runtime made on a thread of
    /// Verve's own (a worker, an isolate), or after [`set_thread_stack`], has it already.
    pub fn set_native_stack_limit(&mut self, bytes: usize) {
        self.context
            .runtime_limits_mut()
            .set_native_stack_limit(bytes);
    }

    /// 复制当前 realm 的 `URL.createObjectURL` 已有存储中的字节。
    /// Copies bytes from this realm's existing `URL.createObjectURL` storage.
    ///
    /// 撤销后不再提供新副本；已交给解码器的副本由宿主管理。本接口不获取远程地址，
    /// 也不授予网络权限，非 blob URL 或不存在的 URL 返回 `None`。
    pub fn object_url_bytes(&self, url: &str) -> Option<Vec<u8>> {
        shared(&self.context).blobs.borrow().bytes(url)
    }

    /// The realm itself, for a host defining natives of its own in it.
    pub fn context(&mut self) -> &mut Context {
        &mut self.context
    }

    /// Snapshot of this runtime's garbage-collected heap statistics.
    pub fn heap_stats(&self) -> boa_engine::heap::HeapStats {
        self.context.heap_stats()
    }
}

#[cfg(feature = "node")]
impl Runtime {
    /// Makes `require` answer every module whose name starts with `prefix` with what `make`
    /// makes for that name — once for each name.
    pub fn define_builtin_family(&mut self, prefix: &str, make: ModuleMaker) {
        shared(&self.context)
            .families
            .borrow_mut()
            .push((prefix.to_owned(), make));
    }

    /// Makes `require(name)` — and `require("node:" + name)` — answer `exports`.
    pub fn define_builtin(&mut self, name: &str, exports: JsValue) {
        shared(&self.context)
            .builtins
            .borrow_mut()
            .insert(name.to_owned(), exports);
    }

    /// What `require(specifier)` answers, asked from native code: a built-in — the host's own
    /// (`obsidian`, `electron`), or Node's, with or without `node:` — or a file by its absolute
    /// path. A relative name is resolved against `process.cwd()`.
    pub fn require(&mut self, specifier: &str) -> Result<JsValue, String> {
        let result = require(&mut self.context, specifier);
        self.run_microtasks();
        result.map_err(|error| describe(&mut self.context, &error))
    }

    /// A `require` function of no module's — what Electron's renderer has as `window.require`,
    /// which desktop plugins call (`window.require('fs')`): built-ins by either name, files by
    /// absolute path, relative names against `process.cwd()`; with `resolve` and `cache`. The
    /// host puts it on `window` itself, if it has one.
    pub fn global_require(&mut self) -> JsValue {
        let cwd = PathBuf::from(shared(&self.context).cwd.borrow().clone());
        self.global_require_in(&cwd)
    }

    /// [`Self::global_require`] resolving relative names against `dir`: a page's `require`
    /// resolves against the folder of the page.
    pub fn global_require_in(&mut self, dir: &Path) -> JsValue {
        modules::require_function(&mut self.context, dir, None).expect("a require function is made")
    }

    /// Runs `source` in the Node-selected format at `filename`: CommonJS exports or the
    /// synchronous ESM namespace. Use [`Self::load_esm`] for graphs with top-level await.
    /// A module's own `require` resolves relative names against the folder it is in.
    pub fn load_module(&mut self, filename: &Path, source: &str) -> Result<JsValue, String> {
        self.run_module(filename, source).map_err(|error| {
            // A module that throws as it runs is an uncaught error: on the console with where.
            report(&mut self.context, &error);
            describe(&mut self.context, &error)
        })
    }

    /// [`Self::load_module`] that hands the error back instead of reporting it, for a host that
    /// decides what a module that throws means (an Electron app's entry).
    pub fn run_module(&mut self, filename: &Path, source: &str) -> JsResult<JsValue> {
        let path = esm::absolute(filename, &self.context);
        let result = (|| match modules::format(&path, source, &mut self.context)? {
            modules::Format::Module => {
                let loader = shared(&self.context).esm.clone();
                loader.insert_source(&path, source, &mut self.context)?;
                loader.require(&path, &mut self.context)
            }
            modules::Format::CommonJs(script) => {
                modules::run_module_with(&mut self.context, &path, source, None, script)
            }
        })();
        self.run_microtasks();
        result
    }
}

impl Runtime {
    /// Loads native ESM source. The promise fulfills with its namespace; top-level await may
    /// leave it pending until the host drives timers or completes the awaited operation.
    pub fn load_esm(
        &mut self,
        filename: &Path,
        source: &str,
    ) -> Result<boa_engine::object::builtins::JsPromise, String> {
        let loader = shared(&self.context).esm.clone();
        let result = loader
            .insert_source(filename, source, &mut self.context)
            .and_then(|url| loader.start(&url, &mut self.context));
        self.run_microtasks();
        result.map_err(|error| describe(&mut self.context, &error))
    }

    /// Imports a URL, package, builtin or file relative to `parent` (or process.cwd()).
    /// Resolution failures are rejected promises, as dynamic import failures are in Node.
    pub fn import_module(
        &mut self,
        specifier: &str,
        parent: Option<&Path>,
    ) -> Result<boa_engine::object::builtins::JsPromise, String> {
        let loader = shared(&self.context).esm.clone();
        let result = loader
            .resolve(
                specifier,
                parent,
                esm_resolve::Mode::Import,
                true,
                &mut self.context,
            )
            .and_then(|url| loader.start(&url, &mut self.context));
        let promise = match result {
            Ok(promise) => Ok(promise),
            Err(error) => boa_engine::object::builtins::JsPromise::reject(error, &mut self.context),
        };
        self.run_microtasks();
        promise.map_err(|error| describe(&mut self.context, &error))
    }

    /// Additional package conditions, following Node's --conditions. Defaults stay Node's;
    /// browser conditions are opt-in and never grant network permissions.
    #[cfg(feature = "node")]
    pub fn set_module_conditions(&mut self, conditions: Vec<String>) {
        shared(&self.context).esm.conditions(conditions);
    }

    /// Forgets a module run from `filename`, so loading it again runs it afresh — what
    /// disabling a plugin and enabling it again needs.
    #[cfg(feature = "node")]
    pub fn forget_module(&mut self, filename: &Path) {
        modules::forget(&mut self.context, filename);
    }

    /// Runs a script in the global scope. For tests and for a host's own probing.
    pub fn eval(&mut self, source: &str) -> Result<JsValue, String> {
        let result = self.context.eval(Source::from_bytes(source));
        self.run_microtasks();
        result.map_err(|error| describe(&mut self.context, &error))
    }

    /// Calls `function` with `this` and `args`, then runs the microtasks it queued.
    pub fn call(
        &mut self,
        function: &JsValue,
        this: &JsValue,
        args: &[JsValue],
    ) -> Result<JsValue, String> {
        let result = call(&mut self.context, function, this, args);
        self.run_microtasks();
        result.map_err(|error| describe(&mut self.context, &error))
    }

    /// Runs every queued microtask, and the ones they queue, until there are none.
    pub fn run_microtasks(&mut self) {
        let _timed = timing::span(timing::Account::Micro);
        let _ = self.context.run_jobs();
        #[cfg(feature = "code-cache")]
        code_cache::flush(&mut self.context, false);
    }

    /// Where IndexedDB keeps its databases — one JSON file each. With none, they live in memory
    /// for as long as the runtime does.
    #[cfg(feature = "indexeddb")]
    pub fn set_storage_dir(&mut self, dir: Option<PathBuf>) {
        indexeddb::set_dir(&self.context, dir);
    }

    /// Installs a host-managed, origin-partitioned IndexedDB backend (used by sandboxed browser
    /// renderers to proxy IndexedDB over host IPC). Inherited by Dedicated Workers.
    #[cfg(feature = "indexeddb")]
    pub fn set_idb_backend(&mut self, backend: Option<std::sync::Arc<dyn indexeddb::IdbBackend>>) {
        indexeddb::set_backend(&self.context, backend);
    }

    /// Installs a cross-process `BroadcastChannel` relay shared by this realm, its frames, and
    /// any Dedicated Workers it spawns.
    pub fn set_broadcast_relay(
        &mut self,
        relay: Option<std::sync::Arc<dyn messaging::BroadcastRelay>>,
    ) {
        shared(&self.context).broadcast.borrow().set_relay(relay);
    }

    /// Delivers a serialized [`clone::Cloned`] `BroadcastChannel` message received from another
    /// OS renderer process into matching open channels in this isolate and its workers.
    pub fn deliver_broadcast(
        &self,
        origin: origin::OriginValue,
        name: &str,
        payload: &[u8],
    ) -> bool {
        let Ok(data) = clone::Cloned::from_bytes(payload) else {
            return false;
        };
        shared(&self.context)
            .broadcast
            .borrow()
            .deliver_external(name, &origin, data)
    }

    /// One beat of the workers this realm started: their messages delivered both ways, their
    /// timers run. Answers whether anything happened.
    pub fn run_workers(&mut self) -> bool {
        self.poll_workers(None)
    }

    /// [`Runtime::run_workers`], stopping at `deadline` once something has been heard: what is
    /// left is heard on a later call.
    pub fn run_workers_until(&mut self, deadline: web_time::Instant) -> bool {
        self.poll_workers(Some(deadline))
    }

    fn poll_workers(&mut self, deadline: Option<web_time::Instant>) -> bool {
        let busy = network::poll(&mut self.context, deadline) > 0;
        #[cfg(feature = "web-worker")]
        let busy = worker::run_workers(&mut self.context, deadline) || busy;
        #[cfg(feature = "node")]
        let busy = worker_threads::poll(&mut self.context) || busy;
        let busy = messaging::poll(&mut self.context) || busy;
        #[cfg(feature = "node")]
        let busy = addon::poll(&mut self.context) || busy;
        #[cfg(feature = "node")]
        let busy = hooks::drain_destroys(&mut self.context) || busy;
        self.run_microtasks();
        busy
    }

    /// A handle any thread can use to stop the script this runtime is running; see
    /// [`isolate::Isolate::interrupt`].
    pub fn interrupt_handle(&mut self) -> isolate::InterruptHandle {
        self.context.interrupt_handle()
    }

    /// Waits, up to `timeout`, until a worker busy with a message has something for this realm;
    /// answers whether one has. The window never needs it — it hears its workers on its beat —
    /// but a host on a test's clock has to let their threads catch up.
    #[cfg(feature = "web-worker")]
    pub fn wait_for_workers(&mut self, timeout: std::time::Duration) -> bool {
        worker::wait(&self.context, timeout)
    }

    /// What the host's clock says now.
    pub fn now(&self) -> Millis {
        (shared(&self.context).clock)()
    }

    /// Tells the runtime how to wake its host: `waker` is called, from whichever thread has it,
    /// when the network has delivered something or a worker has sent something this realm has
    /// yet to hear. With one set, [`Runtime::next_due`] answers the realm's own timers only —
    /// it no longer asks to be looked at every millisecond while a socket is open or a worker
    /// is busy — so a host can sleep until the earlier of that and a wake.
    pub fn set_waker(&mut self, waker: Option<Waker>) {
        shared(&self.context).wake.set(waker);
    }

    /// A waker for another thread that wakes this realm by whatever waker it has at the time:
    /// the host's, or a [`Focus`]'s while one waits.
    pub fn realm_waker(&self) -> Waker {
        realm_waker(&self.context)
    }

    /// When the earliest timer is due, on the host's clock; `None` when there are none.
    pub fn next_due(&self) -> Option<Millis> {
        self.next_due_held(None)
    }

    /// [`Runtime::next_due`] for a host that holds the timers of `set_timeout_as`'s `throttle`
    /// kind back until `until` (see [`Runtime::run_due_free`]): the others, and a worker's or the
    /// network's, are due as they are.
    pub fn next_due_held(&self, until: Option<Millis>) -> Option<Millis> {
        let state = shared(&self.context);
        let own = state
            .timers
            .borrow()
            .values()
            .map(|timer| match until {
                Some(until) if timer.throttle => timer.due.max(until),
                _ => timer.due,
            })
            .reduce(f64::min);
        let woken = state.wake.is_set();
        // A worker's, on this realm's clock.
        #[cfg(feature = "web-worker")]
        let worker = worker::next_due(&self.context, woken).map(|wait| self.now() + wait);
        #[cfg(not(feature = "web-worker"))]
        let worker = None;
        #[cfg(feature = "node")]
        let (pending, alive) = (
            worker_threads::has_pending(&self.context),
            worker_threads::alive(&self.context),
        );
        #[cfg(not(feature = "node"))]
        let (pending, alive) = (false, false);
        let worker = if pending || messaging::has_pending(&self.context) {
            Some(self.now())
        } else {
            worker
        };
        let looking = network::active(&self.context) && (!woken || network::queued(&self.context))
            || !woken
                && (messaging::active(&self.context) || addon::has_active(&self.context) || alive);
        let own = if looking {
            Some(own.map_or(self.now() + 1., |due| due.min(self.now() + 1.)))
        } else {
            own
        };
        match (own, worker) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }

    /// Fires every timer due by now, in the order they fall due, and the microtasks each one
    /// queues. A timer set by a callback here waits for the next call even if it is due at once,
    /// so a `setTimeout(f, 0)` that sets itself again cannot hold the host in this loop.
    /// Answers how many fired.
    pub fn run_due(&mut self) -> usize {
        self.run_due_until(None)
    }

    /// [`Runtime::run_due`], stopping at `deadline` once one has fired: the rest stay due, and
    /// fire on a later call — as a browser spreads a burst of tasks over its frames.
    pub fn run_due_until(&mut self, deadline: Option<web_time::Instant>) -> usize {
        self.run_timers(deadline, false)
    }

    /// [`Runtime::run_due`] for the timers a host that throttles does not hold: every one but
    /// those `set_timeout_as` was told to `throttle`.
    pub fn run_due_free(&mut self) -> usize {
        self.run_timers(None, true)
    }

    fn run_timers(&mut self, deadline: Option<web_time::Instant>, only_free: bool) -> usize {
        let _timed = timing::span(timing::Account::Timers);
        network::poll(&mut self.context, deadline);
        // Drain N-API GC finalizers and async_hooks destroy events before `setImmediate`/timers so
        // `test_async_context/test-gcable*` and `test_make_callback/test-async-hooks` observe them.
        #[cfg(feature = "node")]
        if addon::poll(&mut self.context) | hooks::drain_destroys(&mut self.context) {
            self.run_microtasks();
        }
        let now = self.now();
        let state = shared(&self.context);
        let mut due: Vec<(Millis, u32)> = state
            .timers
            .borrow()
            .iter()
            .filter(|(_, timer)| timer.due <= now && !(only_free && timer.throttle))
            .map(|(id, timer)| (timer.due, *id))
            .collect();
        due.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1.cmp(&b.1)));
        let mut fired = 0;
        for (_, id) in due {
            // Cleared by a callback that fired before it.
            let Some((callback, args)) = ({
                let mut timers = state.timers.borrow_mut();
                match timers.get_mut(&id) {
                    None => None,
                    Some(timer) => {
                        let fire = (timer.callback.clone(), timer.args.clone());
                        match timer.repeat {
                            Some(every) => timer.due = now + every,
                            None => {
                                timers.remove(&id);
                            }
                        }
                        Some(fire)
                    }
                }
            }) else {
                continue;
            };
            fired += 1;
            timing::count(timing::Counter::TimersFired, 1);
            if let Err(error) = call(&mut self.context, &callback, &JsValue::undefined(), &args) {
                report(&mut self.context, &error);
            }
            self.run_microtasks();
            if deadline.is_some_and(|deadline| web_time::Instant::now() >= deadline) {
                break;
            }
        }
        // The IndexedDB databases changed since they were last written, if it is time.
        #[cfg(feature = "indexeddb")]
        state.idb.borrow_mut().flush_due(now);
        fired
    }

    /// Whether the timer `id` is still set.
    pub fn has_timer(&self, id: u32) -> bool {
        shared(&self.context).timers.borrow().contains_key(&id)
    }

    /// How many timers are set.
    pub fn timer_count(&self) -> usize {
        shared(&self.context).timers.borrow().len()
    }

    /// Each pending timer as its callback's name, its source when it has none, and when it
    /// is due: for finding what a script left running.
    pub fn pending_timers(&mut self) -> Vec<String> {
        let timers: Vec<(Millis, Option<Millis>, JsValue)> = shared(&self.context)
            .timers
            .borrow()
            .values()
            .map(|t| (t.due, t.repeat, t.callback.clone()))
            .collect();
        timers
            .into_iter()
            .map(|(due, repeat, callback)| {
                let name = callback
                    .as_object()
                    .and_then(|f| f.get(js_string!("name"), &mut self.context).ok())
                    .map(|n| print(&n))
                    .unwrap_or_default();
                let name = if name.is_empty() {
                    callback
                        .as_object()
                        .and_then(|f| f.get(js_string!("toString"), &mut self.context).ok())
                        .and_then(|to| call(&mut self.context, &to, &callback, &[]).ok())
                        .map(|s| print(&s).chars().take(120).collect())
                        .unwrap_or_default()
                } else {
                    name
                };
                format!(
                    "{name} due {due}{}",
                    repeat.map(|r| format!(" every {r}")).unwrap_or_default()
                )
            })
            .collect()
    }

    /// Takes what was written to the console since the last time it was taken.
    pub fn take_console(&mut self) -> Vec<ConsoleLine> {
        std::mem::take(&mut *shared(&self.context).console.borrow_mut())
    }

    /// Runs the collector, so what nothing holds any more is gone.
    pub fn collect_garbage(&mut self) {
        self.context.collect_gc();
    }

    /// Runs a full GC and drains all pooled empty Immix blocks back to the system allocator,
    /// minimising idle RSS when an isolate enters a quiet state.
    pub fn trim_idle_memory(&mut self) {
        self.context.collect_gc();
        self.context.heap_mut().trim_free_pools(0);
    }

    /// Flushes JIT machine code, feedback vectors, inline caches, and idle GC/allocator pools
    /// for a hibernated background isolate while preserving all live JavaScript state.
    pub fn release_idle_caches(&mut self) {
        native::release_host_keys();
        self.context.release_idle_caches();
    }
}

/// The runtime's shared state, from inside a native function.
/// [`Runtime::realm_waker`], from a native function of the realm.
pub fn realm_waker(context: &Context) -> Waker {
    let slot = std::sync::Arc::clone(&shared(context).wake);
    std::sync::Arc::new(move || slot.wake())
}

pub(crate) fn shared(context: &Context) -> Rc<Shared> {
    context
        .get_data::<Rc<Shared>>()
        .cloned()
        .expect("verve installed its state")
}

/// What `require(specifier)` answers, from a host's native function; see [`Runtime::require`].
#[cfg(feature = "node")]
pub fn require(context: &mut Context, specifier: &str) -> JsResult<JsValue> {
    let cwd = PathBuf::from(shared(context).cwd.borrow().clone());
    modules::require(context, &cwd, specifier, None)
}

/// Clears the timer `id`, from a host's native function (`registerInterval`'s cleanup).
pub fn clear_timer(context: &Context, id: u32) {
    shared(context).timers.borrow_mut().remove(&id);
}

/// What the host's clock says now, from inside a native function.
pub fn now(context: &Context) -> Millis {
    (shared(context).clock)()
}

/// Writes a line to the console the host reads with [`Runtime::take_console`].
pub fn console_line(context: &Context, level: Level, text: String) {
    console_line_at(context, level, text, None);
}

/// [`console_line`] for a line that knows where it comes from, as an uncaught error does; with
/// none, the sink is told the line of the script that called the console.
pub(crate) fn console_line_at(
    context: &Context,
    level: Level,
    text: String,
    at: Option<SourcePos>,
) {
    let state = shared(context);
    #[cfg(feature = "node")]
    if let Some(profile) = state.profile.borrow().as_ref() {
        profile.console(level, &text);
        return;
    }
    // The sink is copied out first: one that writes to this console again must not find the
    // cell borrowed.
    let sink = state.console_sink.borrow().clone();
    if let Some(sink) = sink {
        sink(
            level,
            &text,
            at.or_else(|| embed::call_site(context)).as_ref(),
        );
        return;
    }
    if state.echo {
        eprintln!("[verve {level:?}] {text}");
    }
    state.console.borrow_mut().push(ConsoleLine { level, text });
}

/// Where an error was thrown: the first few frames of its stack, enough to find the line.
pub fn thrown_at(context: &mut Context, error: &JsError) -> String {
    let Ok(value) = error.clone().into_opaque(context) else {
        return String::new();
    };
    let Some(object) = value.as_object() else {
        return String::new();
    };
    let stack = object
        .get(js_string!("stack"), context)
        .ok()
        .and_then(|v| v.as_string())
        .map(|s| s.to_std_string_escaped())
        .unwrap_or_default();
    stack
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .take(4)
        .map(short_frame)
        .collect::<Vec<_>>()
        .join("; ")
}

/// A frame with its file named from the plugins folder on — `calendar/main.js:6428:20` —
/// rather than from the disk's root.
fn short_frame(frame: &str) -> String {
    let marker = ["plugins\\", "plugins/"]
        .iter()
        .filter_map(|m| frame.rfind(m).map(|at| at + m.len()))
        .max();
    let Some(start) = marker else {
        return frame.to_owned();
    };
    let open = frame[..start].rfind('(').map_or(0, |at| at + 1);
    format!("{}{}", &frame[..open], frame[start..].replace('\\', "/"))
}

/// An error as one line: `TypeError: x is not a function`.
pub fn describe(context: &mut Context, error: &JsError) -> String {
    let value = match error.clone().into_opaque(context) {
        Ok(value) => value,
        Err(_) => return error.to_string(),
    };
    if let Some(object) = value.as_object() {
        let name = object
            .get(js_string!("name"), context)
            .ok()
            .and_then(|v| v.as_string())
            .map(|s| s.to_std_string_escaped());
        let message = object
            .get(js_string!("message"), context)
            .ok()
            .and_then(|v| v.as_string())
            .map(|s| s.to_std_string_escaped());
        if let (Some(name), Some(message)) = (name, message) {
            return format!("{name}: {message}");
        }
    }
    value.display().to_string()
}

/// Calls `function` if it is callable, and throws the TypeError JavaScript would if not.
pub fn call(
    context: &mut Context,
    function: &JsValue,
    this: &JsValue,
    args: &[JsValue],
) -> JsResult<JsValue> {
    match function.as_callable() {
        Some(callable) => callable.call(this, args, context),
        None => Err(JsNativeError::typ()
            .with_message(format!("{} is not a function", function.display()))
            .into()),
    }
}

/// A value as `console.log` prints it: strings as they are, everything else as JavaScript
/// would show it.
pub fn print(value: &JsValue) -> String {
    match value.as_string() {
        Some(text) => text.to_std_string_escaped(),
        None => value.display().to_string(),
    }
}

pub(crate) fn microtask(context: &mut Context, callback: JsValue, args: Vec<JsValue>) {
    context.enqueue_job(PromiseJob::from_callback(callback, args, None).into());
}

#[cfg(feature = "native-http")]
pub(crate) fn next_tick(context: &mut Context, callback: JsValue, args: Vec<JsValue>) {
    let jobs = shared(context).jobs.clone();
    jobs.push_next_tick(PromiseJob::from_callback(callback, args, None), context);
}

/// A console line, written as Node's console writes it (`util.format`): `%s` and the rest
/// filled in, objects as `util.inspect` shows them. A value whose own inspect function throws
/// is written plainly rather than lose the line.
fn log(level: Level, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let text = match util::console_text(args, context) {
        Ok(text) => text,
        Err(_) => args.iter().map(print).collect::<Vec<_>>().join(" "),
    };
    let indent = "  ".repeat(shared(context).console_depth.get());
    let text = if indent.is_empty() {
        text
    } else {
        text.replace('\n', &format!("\n{indent}"))
    };
    console_line(context, level, format!("{indent}{text}"));
    Ok(JsValue::undefined())
}

/// `console.time`'s and `console.count`'s label: `default` when none is given.
fn console_label(args: &[JsValue], context: &mut Context) -> JsResult<String> {
    match args.first() {
        None => Ok("default".to_owned()),
        Some(v) if v.is_undefined() => Ok("default".to_owned()),
        Some(v) => Ok(v.to_string(context)?.to_std_string_escaped()),
    }
}

/// `timeLog` and `timeEnd`: how long since the label's `time`, written as Chrome writes it.
fn console_time(args: &[JsValue], context: &mut Context, end: bool) -> JsResult<JsValue> {
    let label = console_label(args, context)?;
    let started = {
        let state = shared(context);
        let mut timers = state.console_timers.borrow_mut();
        if end {
            timers.remove(&label)
        } else {
            timers.get(&label).copied()
        }
    };
    let Some(started) = started else {
        console_line(
            context,
            Level::Warn,
            format!("Timer '{label}' does not exist"),
        );
        return Ok(JsValue::undefined());
    };
    let elapsed = (shared(context).clock)() - started;
    let mut text = format!("{label}: {elapsed:.3} ms");
    for extra in args.iter().skip(1) {
        text.push(' ');
        text.push_str(&print(extra));
    }
    console_line(context, Level::Log, text);
    Ok(JsValue::undefined())
}

fn console_group(args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    if !args.is_empty() {
        log(Level::Log, args, context)?;
    }
    let state = shared(context);
    state.console_depth.set(state.console_depth.get() + 1);
    Ok(JsValue::undefined())
}

fn clear_timer_native(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let given = args.first().cloned().unwrap_or_default();
    // A number, or a `Timeout` from `require('timers')`, which turns into its number.
    let id = if given.is_object() {
        given.to_number(context)?
    } else {
        given.as_number().unwrap_or(f64::NAN)
    };
    if id.is_finite() {
        clear_timer(context, id as u32);
    }
    Ok(JsValue::undefined())
}

#[cfg(test)]
#[path = "lib_tests.rs"]
mod tests;
