//! Create the realm, shared host state, and globals for a new runtime.

#[cfg(feature = "node")]
use crate::ProcessInfo;
#[cfg(feature = "napi")]
use crate::addon;
#[cfg(feature = "code-cache")]
use crate::code_cache;
#[cfg(feature = "jit")]
use crate::embed;
#[cfg(feature = "indexeddb")]
use crate::indexeddb;
#[cfg(feature = "wasm")]
use crate::wasm;
use crate::{
    Millis, Runtime, Shared, THREAD_STACK, blob, esm, globals, hooks, jobs, messaging, network,
    node, vfs,
};
#[cfg(feature = "node")]
use boa_engine::JsObject;
use boa_engine::context::{ContextBuilder, snapshot::CompiledRealmSnapshot};
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashMap};
use std::rc::Rc;

impl Runtime {
    /// A runtime on the system's monotonic clock.
    pub fn new() -> Self {
        Self::with_bindings(node::DEFAULT)
    }

    /// 仅安装网页宿主，不提供 Node 全局、Node Worker 或本地模块。
    /// 网络与文件权限仍需由嵌入方按页面策略设置。
    pub fn new_web() -> Self {
        Self::with_bindings(node::WEB)
    }

    pub(crate) fn with_bindings(bindings: node::Bindings) -> Self {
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
}
