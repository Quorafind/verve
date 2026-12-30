//! Shared sandbox initialization for browser and headless page hosts.

use std::sync::Arc;
use std::time::{Duration, Instant};

#[cfg(feature = "node-host")]
use verve::boa_engine::JsString;
use verve::{FsAccess, NetworkRule, Permissions, Runtime};

/// Maximum live JIT-compiled machine code bytes per browser tab isolate (12 MiB, packed via
/// W^X code slabs; size-scaled T1 admission keeps one-shot init blobs from saturating the budget
/// so hot SPA/video loops compile cleanly while post-load sweeps reclaim startup functions).
#[cfg(feature = "jit")]
pub(crate) const TAB_JIT_MAX_LIVE_BYTES: usize = 12 * 1024 * 1024;

/// Maximum cumulative JIT-compiled machine code bytes over a tab's lifetime (64 MiB).
#[cfg(feature = "jit")]
pub(crate) const TAB_JIT_MAX_TOTAL_BYTES: usize = 64 * 1024 * 1024;

/// Maximum number of JIT-compiled functions over a tab's lifetime.
#[cfg(feature = "jit")]
pub(crate) const TAB_JIT_MAX_COMPILED_FUNCS: u64 = 12_000;

/// T1 baseline compilation threshold for browser tab isolates: filters out one-shot SPA/module
/// init helpers (< 192 calls) so the 12 MiB live code budget stays headroom-rich for late-loading
/// player/UI bundles, while genuine hot loops still tier up within ~0.3 ms via `JumpLoop` ticks.
#[cfg(feature = "jit")]
pub(crate) const TAB_JIT_THRESHOLD: u32 = 192;

/// Builds a strictly sandboxed browser [`Runtime`]: outbound network allowed (to its workers
/// too), zero filesystem access, web-standard ESM resolution, and all Node globals removed from
/// the global object. The caller owns any disk-backed code cache setup.
pub(crate) fn sandbox_runtime(
    transport: Option<Arc<dyn verve::transport::Transport>>,
    proxy: Option<verve::ProxyEnv>,
) -> Runtime {
    if verve::timing::enabled() {
        verve::timing::reset();
        verve::timing::tick_at(Instant::now() + Duration::from_millis(500));
    }
    #[cfg(feature = "node-host")]
    let mut runtime = Runtime::new();
    #[cfg(not(feature = "node-host"))]
    let mut runtime = Runtime::new_web();
    runtime.set_browser_identity(env!("CARGO_PKG_VERSION"));
    verve_page::memory::configure_page(&mut runtime);
    // Balance GC responsiveness and memory compactness for browser tabs: 10 MiB initial budget,
    // 130% heap growth factor, and 10 MiB external off-heap budget avoid startup GC churn while
    // keeping discarded DASH `ArrayBuffer`s compact so single-video RAM stays well under 500 MB.
    runtime
        .context()
        .heap_mut()
        .configure_memory_tuning(10 * 1024 * 1024, 130, 10 * 1024 * 1024);
    // Discard unconsumed page `console.*` lines so noisy sites/players cannot grow `Shared.console`
    // without bound inside `verve-browser`.
    runtime.set_console_sink(Some(Box::new(|_, _, _| {})));
    #[cfg(feature = "jit")]
    {
        let opts = runtime.jit_options_mut();
        // Clamp per-tab executable code budgets so untrusted web pages cannot exhaust JIT memory.
        opts.max_live_code_bytes = opts.max_live_code_bytes.min(TAB_JIT_MAX_LIVE_BYTES);
        opts.max_total_code_bytes = opts.max_total_code_bytes.min(TAB_JIT_MAX_TOTAL_BYTES);
        opts.max_compiled_functions = opts.max_compiled_functions.min(TAB_JIT_MAX_COMPILED_FUNCS);
        if opts.threshold > 0 {
            opts.threshold = opts.threshold.max(TAB_JIT_THRESHOLD);
        }
    }
    let permissions = Permissions {
        outbound: vec![NetworkRule {
            host: None,
            port: None,
        }],
        fs_read: FsAccess::Only(Vec::new()),
        fs_write: FsAccess::Only(Vec::new()),
        ..Permissions::default()
    };
    // A page's workers reach the network as the page does (their `XMLHttpRequest`, `fetch`).
    runtime.set_worker_permissions(permissions.clone());
    runtime.set_permissions(permissions);
    if let Some(proxy) = proxy {
        runtime.set_proxy_env(Some(proxy));
    }
    // Every tab's requests, its frames' and its workers' too, go over the process's connections.
    runtime.set_transport(transport);
    #[cfg(feature = "node-host")]
    {
        runtime.set_web_modules(true);
        let context = runtime.context();
        let global = context.global_object();
        for name in verve::NODE_GLOBALS {
            let _ = global.delete_property_or_throw(JsString::from(name), context);
        }
    }
    runtime
}
