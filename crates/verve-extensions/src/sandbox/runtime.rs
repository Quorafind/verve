//! Sandboxed [`verve::Runtime`] construction for extension background workers and extension pages.
//!
//! Enforces zero Node globals, zero host filesystem access, web-only module rules, memory & JIT
//! budgets, MV3 CSP `eval` / `Function` blocking, outbound URL filtering, and native
//! `chrome-extension://` serving directly from [`ExtensionVfs`].

use std::rc::Rc;
use std::sync::Arc;

use url::Url;
use verve::boa_engine::{Context, JsString, JsValue, NativeFunction, js_string};
use verve::browser_net::{
    BrowserNet, Decider, Decision, NetError, RequestFilter, RequestHead, ResourceType, Responder,
};
use verve::{FsAccess, NetworkRule, Permissions, Runtime};

use crate::sandbox::{ExtensionVfs, SandboxPolicy};

/// Builds a strictly sandboxed [`Runtime`] configured according to `policy` and backed by `vfs`.
pub fn build_sandboxed_runtime(
    policy: &SandboxPolicy,
    vfs: ExtensionVfs,
    transport: Option<Arc<dyn verve::transport::Transport>>,
) -> Runtime {
    #[cfg(feature = "node-host")]
    let mut runtime = Runtime::new();
    #[cfg(not(feature = "node-host"))]
    let mut runtime = Runtime::new_web();

    runtime.context().heap_mut().configure_memory_tuning(
        policy.quota.initial_heap_bytes,
        policy.quota.heap_growth_percent,
        policy.quota.external_heap_bytes,
    );
    #[cfg(feature = "jit")]
    {
        let opts = runtime.jit_options_mut();
        opts.max_live_code_bytes = opts
            .max_live_code_bytes
            .min(policy.quota.jit_max_live_bytes);
        opts.max_total_code_bytes = opts
            .max_total_code_bytes
            .min(policy.quota.jit_max_total_bytes);
        opts.max_compiled_functions = opts
            .max_compiled_functions
            .min(policy.quota.jit_max_compiled_funcs);
    }

    let permissions = Permissions {
        outbound: vec![NetworkRule {
            host: None,
            port: None,
        }],
        fs_read: FsAccess::Only(Vec::new()),
        fs_write: FsAccess::Only(Vec::new()),
        worker: false,
        addon: false,
        ..Permissions::default()
    };
    runtime.set_permissions(permissions);
    runtime.set_transport(transport);
    runtime.set_request_filter(Some(Arc::new(ExtensionNetFilter {
        policy: policy.clone(),
    })));
    runtime.set_browser_net(Some(Rc::new(ExtensionBrowserNet {
        policy: policy.clone(),
        vfs: vfs.clone(),
    })));
    runtime.set_web_modules(true);
    install_vfs_module_source(&mut runtime, &policy.extension_id, vfs);
    strip_node_globals(runtime.context());
    install_worker_scope_globals(runtime.context(), &policy.extension_id);
    if !policy.csp.allows_eval() {
        enforce_csp_no_eval(runtime.context());
    }
    runtime
}

/// Hooks `verve`'s native ES module loader directly onto `vfs` so `"type": "module"` background
/// service workers and `<script type="module">` background pages resolve static `import` and
/// dynamic `import()` strictly within `chrome-extension://<own_id>/...`.
pub(crate) fn install_vfs_module_source(
    runtime: &mut Runtime,
    extension_id: &crate::id::ExtensionId,
    vfs: ExtensionVfs,
) {
    let own_host = extension_id.as_str().to_owned();
    runtime.set_dynamic_module_fetcher(None);
    runtime.set_module_source(Some(Rc::new(move |url: &Url| {
        if url.scheme() != "chrome-extension" {
            return None;
        }
        let host = url.host_str()?;
        if !host.eq_ignore_ascii_case(&own_host) {
            return None;
        }
        let rel = url.path().trim_start_matches('/');
        vfs.read_utf8(rel).ok().map(Rc::from)
    })));
}

/// Installs minimal `ServiceWorkerGlobalScope` web globals (`self`, `location`, relative-URL
/// `fetch()`, and event listener stubs) needed by real MV3 service workers such as uBlock Origin
/// Lite and Dark Reader before any extension script executes.
pub(crate) fn install_worker_scope_globals(
    context: &mut Context,
    extension_id: &crate::id::ExtensionId,
) {
    install_worker_scope_globals_at(context, extension_id, "");
}

/// Same as [`install_worker_scope_globals`], anchored at `entry_path` (e.g.
/// `"background/index.js"`) so `self.location.href` and relative `fetch("../config/...")` resolve
/// against the service worker's true directory, matching Chrome MV3.
pub(crate) fn install_worker_scope_globals_at(
    context: &mut Context,
    extension_id: &crate::id::ExtensionId,
    entry_path: &str,
) {
    let base_url = extension_id.url_for(entry_path);
    let escaped = serde_json::to_string(&base_url).unwrap_or_else(|_| "\"\"".to_owned());
    let bootstrap = format!(
        r#"(function(baseUrl) {{
            if (typeof globalThis.self === 'undefined') {{
                globalThis.self = globalThis;
            }}
            if (typeof globalThis.ServiceWorkerGlobalScope === 'undefined') {{
                globalThis.ServiceWorkerGlobalScope = function ServiceWorkerGlobalScope() {{}};
            }}
            try {{
                globalThis.location = new URL(baseUrl);
            }} catch (_) {{}}
            if (typeof globalThis.fetch === 'function') {{
                const nativeFetch = globalThis.__verveNativeFetch || globalThis.fetch;
                globalThis.__verveNativeFetch = nativeFetch;
                globalThis.fetch = function(input, init) {{
                    if (typeof input === 'string' && !/^[a-zA-Z][a-zA-Z0-9+.-]*:/.test(input)) {{
                        try {{
                            input = new URL(input, baseUrl).href;
                        }} catch (_) {{}}
                    }}
                    return nativeFetch.call(globalThis, input, init);
                }};
            }}
            if (typeof globalThis.addEventListener !== 'function') {{
                const listeners = new Map();
                globalThis.addEventListener = function(type, fn) {{
                    if (typeof fn !== 'function') return;
                    let list = listeners.get(type);
                    if (!list) {{ list = new Set(); listeners.set(type, list); }}
                    list.add(fn);
                }};
                globalThis.removeEventListener = function(type, fn) {{
                    const list = listeners.get(type);
                    if (list) list.delete(fn);
                }};
            }}
        }})({escaped});"#
    );
    let _ = context.eval(verve::boa_engine::Source::from_bytes(bootstrap.as_bytes()));
}

/// Removes every Node global from the active realm (when compiled with `node-host` or similar).
pub fn strip_node_globals(context: &mut Context) {
    #[cfg(feature = "node-host")]
    {
        let global = context.global_object();
        for name in verve::NODE_GLOBALS {
            let _ = global.delete_property_or_throw(JsString::from(name), context);
        }
    }
    #[cfg(not(feature = "node-host"))]
    {
        // Even in web builds, ensure `process`, `require`, `Buffer`, `global` are absent.
        let global = context.global_object();
        for name in [
            "process",
            "require",
            "Buffer",
            "module",
            "exports",
            "__dirname",
            "__filename",
        ] {
            let _ = global.delete_property_or_throw(JsString::from(name), context);
        }
    }
}

/// Hardens the current realm against `eval()` and `new Function()` when CSP forbids
/// `'unsafe-eval'` (the mandatory MV3 default for extension pages and service workers).
pub fn enforce_csp_no_eval(context: &mut Context) {
    let blocked_eval = NativeFunction::from_fn_ptr(|_, _, _| {
        Err(verve::native::type_error(
            "EvalError: Refused to evaluate a string as JavaScript because 'unsafe-eval' is not an allowed source of script in the Content Security Policy.",
        ))
    })
    .to_js_function(context.realm());
    let global = context.global_object();
    let _ = global.set(js_string!("eval"), blocked_eval.clone(), false, context);
    // Replace global `Function` constructor with a throwing guard while keeping `Function.prototype`
    // intact so `fn instanceof Function` and `.bind`/`.call`/`.apply` keep working normally.
    let fn_proto = context.intrinsics().constructors().function().prototype();
    let guard = verve::boa_engine::object::FunctionObjectBuilder::new(
        context.realm(),
        NativeFunction::from_fn_ptr(|_, _, _| {
            Err(verve::native::type_error(
                "EvalError: Refused to compile string via Function constructor under extension CSP.",
            ))
        }),
    )
    .name("Function")
    .length(1)
    .constructor(true)
    .build();
    let _ = guard.set(js_string!("prototype"), fn_proto, false, context);
    let _ = global.set(js_string!("Function"), JsValue::from(guard), false, context);
}

struct ExtensionNetFilter {
    policy: SandboxPolicy,
}

impl RequestFilter for ExtensionNetFilter {
    fn for_document(&self, _url: &Url) -> Arc<dyn RequestFilter> {
        Arc::new(Self {
            policy: self.policy.clone(),
        })
    }

    fn blocks(&self, url: &Url, _kind: ResourceType) -> bool {
        if self.policy.block_direct_network && url.scheme() != "chrome-extension" {
            return true;
        }
        let own_origin = self.policy.extension_id.origin();
        if !self.policy.capabilities.allows_outbound_url(url) {
            return true;
        }
        !self.policy.csp.allows_connect_url(url, &own_origin)
    }
}

struct ExtensionBrowserNet {
    policy: SandboxPolicy,
    vfs: ExtensionVfs,
}

impl BrowserNet for ExtensionBrowserNet {
    fn custom(&self, url: &Url) -> bool {
        url.scheme() == "chrome-extension"
    }

    fn handle(
        &self,
        request: RequestHead,
        _body: Option<Vec<u8>>,
        respond: Responder,
        _cx: &mut Context,
    ) {
        let Ok(parsed) = Url::parse(&request.url) else {
            respond.fail(NetError::from_code(-300));
            return;
        };
        let own = self.policy.extension_id.clone();
        match self
            .vfs
            .serve_url(&parsed, None, Some(&own), &self.policy.capabilities)
        {
            Ok(resource) => {
                let headers = vec![
                    ("content-type".to_owned(), resource.mime.to_owned()),
                    (
                        "content-security-policy".to_owned(),
                        self.policy.csp.as_str().to_owned(),
                    ),
                ];
                respond.head(resource.status, "OK".to_owned(), headers);
                if !resource.bytes.is_empty() {
                    respond.chunk(resource.bytes);
                }
                respond.end();
            }
            Err(_) => {
                respond.fail(NetError::from_code(-6));
            }
        }
    }

    fn before_send(
        &self,
        head: RequestHead,
        _body: Option<&[u8]>,
        decide: Decider<Decision>,
        _cx: &mut Context,
    ) {
        let Ok(parsed) = Url::parse(&head.url) else {
            decide.decide(Decision::Cancel);
            return;
        };
        if self.policy.block_direct_network && parsed.scheme() != "chrome-extension" {
            decide.decide(Decision::Cancel);
            return;
        }
        let own_origin = self.policy.extension_id.origin();
        if !self.policy.capabilities.allows_outbound_url(&parsed)
            || !self.policy.csp.allows_connect_url(&parsed, &own_origin)
        {
            decide.decide(Decision::Cancel);
            return;
        }
        decide.decide(Decision::Continue(head));
    }

    fn cors_schemes(&self) -> Vec<String> {
        vec!["chrome-extension".to_owned()]
    }
}
