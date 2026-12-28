//! Web Workers: `new Worker(url)` runs a script in a realm of its own — another runtime, on a
//! thread of its own — and the two speak by `postMessage`, as a page and its worker do.
//!
//! A worker works while its page does not wait for it: what it does — Dataview indexing a vault
//! note by note, say — happens on its thread, with its own collector, and the window the page is
//! drawn in goes on drawing. A message is copied out of one realm into memory neither owns
//! ([`Cloned`]: objects, arrays, dates, maps, sets, bytes, errors, cycles kept), sent across, and
//! made again on the other side: the worker hears it as soon as it can, its page on its beat
//! ([`crate::Runtime::run_workers`]), never waiting. What a worker writes to its console comes
//! out on its page's.
//!
//! The script comes from a `blob:` address — `URL.createObjectURL(new Blob([code]))`, how
//! bundles ship their workers — a `data:` one, a `file:` one on a `file:` page, or, when the
//! host set [`crate::Runtime::set_worker_host`], an address of the page's own origin that the
//! host fetches (`app://`, `https://`).

pub(crate) mod scope;

use std::cell::RefCell;
use std::collections::VecDeque;
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;
use web_time::Instant;

use boa_engine::{
    Context, JsError, JsObject, JsResult, JsString, JsValue, NativeFunction, js_string,
    native_function::NativeFunctionPointer,
    object::{FunctionObjectBuilder, builtins::JsArray},
    property::{Attribute, PropertyDescriptor},
};

use crate::clone::{Cloned, entries};
use crate::native::{arg, function, get, invoke, js_text, type_error};
use crate::network::fetch::{InternalFetch, fetch_internal};
use crate::streams::when;
use crate::{Level, Runtime, shared};

/// A worker, as its page holds it: the way to its thread, and what came back from it.
pub(crate) struct WorkerSlot {
    pub id: u32,
    pub object: JsObject,
    to: Arc<std::sync::Mutex<Sender<ToWorker>>>,
    from: Receiver<FromWorker>,
    /// What came back and the page has not heard yet.
    heard: VecDeque<FromWorker>,
    progress: Arc<Progress>,
    pub closed: bool,
}

/// A worker's side of its messages, kept in its own runtime: what it sent, and whether it closed.
#[derive(Default)]
pub(crate) struct Port {
    pub outbox: Vec<Cloned>,
    pub closed: bool,
    pub scope: scope::Scope,
}

// ─── The worker's own realm ─────────────────────────────────────────────────────────────────

fn apply_grant_network(runtime: &mut Runtime, grant: &Grant) {
    runtime.set_permissions(grant.permissions.clone());
    runtime.set_cookie_jar(grant.cookie_jar.clone());
    runtime.set_transport(grant.transport.clone());
    runtime.set_request_filter(grant.filter.clone());
    #[cfg(feature = "native-http")]
    for pem in &grant.trusted {
        let _ = runtime.add_trusted_certificates(pem);
    }
    crate::network::set_realm_proxy(runtime.context(), grant.proxy.clone());
}

/// A runtime made a worker's: `self`, `postMessage`, `close`, the `message` listeners.
fn worker_runtime(name: &str, grant: Grant) -> JsResult<Runtime> {
    let mut runtime = Runtime::with_bindings(grant.bindings);
    apply_grant_network(&mut runtime, &grant);
    runtime.set_worker_permissions(grant.permissions);
    // What a worker's own workers are, and the page's limits on modules: stated, never left to
    // the realm's defaults, which are those of `verve run`.
    runtime.set_workers_node(grant.node);
    runtime.set_worker_setup(grant.setup);
    runtime.set_local_modules(!grant.local_refused);
    if !grant.node {
        runtime.set_web_modules(true);
    }
    let context = runtime.context();
    *shared(context).blobs.borrow_mut() = grant.blobs;
    *shared(context).broadcast.borrow_mut() = grant.broadcast;
    #[cfg(feature = "code-cache")]
    shared(context)
        .code_cache_protection
        .borrow_mut()
        .inherit(grant.code_cache_protection);
    *shared(context).port.borrow_mut() = Some(Port::default());
    let global = context.global_object();
    global.set(js_string!("self"), global.clone(), false, context)?;
    global.set(js_string!("name"), JsString::from(name), false, context)?;
    // There to be assigned, as a worker's global scope has them — `onmessage = …` in a strict
    // script needs the property to be there first.
    for handler in ["onmessage", "onerror", "onmessageerror"] {
        context.register_global_property(
            JsString::from(handler),
            JsValue::null(),
            Attribute::all(),
        )?;
    }
    let listeners = JsArray::new(context)?;
    global.define_property_or_throw(
        js_string!("__listeners"),
        PropertyDescriptor::builder()
            .value(listeners)
            .writable(true)
            .enumerable(false)
            .configurable(true),
        context,
    )?;
    let functions: [(&str, usize, NativeFunctionPointer); 5] = [
        ("postMessage", 2, |_, args, cx| {
            let cloned = Cloned::from_value(&arg(args, 0), cx)?;
            if let Some(port) = shared(cx).port.borrow_mut().as_mut() {
                port.outbox.push(cloned);
            }
            Ok(JsValue::undefined())
        }),
        ("close", 0, |_, _, cx| {
            if let Some(port) = shared(cx).port.borrow_mut().as_mut() {
                port.closed = true;
            }
            Ok(JsValue::undefined())
        }),
        ("addEventListener", 2, |_, args, cx| {
            add_listener(&cx.global_object(), args, cx)
        }),
        ("removeEventListener", 2, |_, args, cx| {
            remove_listener(&cx.global_object(), args, cx)
        }),
        ("importScripts", 0, |_, args, cx| {
            scope::import_scripts(args, cx)
        }),
    ];
    for (name, length, f) in functions {
        let function = function(context, name, length, f);
        context.register_global_property(JsString::from(name), function, Attribute::all())?;
    }
    scope::install(context)?;
    #[cfg(feature = "node")]
    if grant.node {
        let require = runtime.global_require();
        runtime.context().register_global_property(
            js_string!("require"),
            require,
            Attribute::all(),
        )?;
    } else if grant.bindings.process.is_some() {
        crate::globals::remove_node_globals(runtime.context())?;
    }
    Ok(runtime)
}

fn listener_key(kind: &JsValue, context: &mut Context) -> JsResult<Option<JsString>> {
    Ok(
        match kind.to_string(context)?.to_std_string_escaped().as_str() {
            "message" => Some(js_string!("__listeners")),
            "error" => Some(js_string!("__error_listeners")),
            _ => None,
        },
    )
}

fn add_listener(target: &JsObject, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let Some(key) = listener_key(&arg(args, 0), context)? else {
        return Ok(JsValue::undefined());
    };
    let listener = arg(args, 1);
    if listener.is_callable()
        && let Some(list) = target.get(key, context)?.as_object()
    {
        JsArray::from_object(list)?.push(listener, context)?;
    }
    Ok(JsValue::undefined())
}

fn remove_listener(
    target: &JsObject,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let Some(key) = listener_key(&arg(args, 0), context)? else {
        return Ok(JsValue::undefined());
    };
    let listener = arg(args, 1);
    let Some(list) = target.get(key.clone(), context)?.as_object() else {
        return Ok(JsValue::undefined());
    };
    let kept: Vec<JsValue> = entries(&list.into(), context)?
        .into_iter()
        .filter(|l| *l != listener)
        .collect();
    target.set(key, JsArray::from_iter(kept, context), false, context)?;
    Ok(JsValue::undefined())
}

fn deliver_event(
    target: &JsObject,
    event: &JsObject,
    prop: JsString,
    list_key: JsString,
    context: &mut Context,
) {
    crate::dom_events::address_event(event, &target.clone().into());
    let mut handlers = Vec::new();
    if let Ok(handler) = target.get(prop, context)
        && handler.is_callable()
    {
        handlers.push(handler);
    }
    if let Ok(list) = target.get(list_key, context)
        && let Ok(list) = entries(&list, context)
    {
        handlers.extend(list);
    }
    for handler in handlers {
        if let Err(error) = crate::call(
            context,
            &handler,
            &target.clone().into(),
            &[event.clone().into()],
        ) {
            crate::report(context, &error);
        }
    }
    crate::dom_events::finish_event(event);
}

/// A `message` event carrying `data`, heard by `target`'s `onmessage` and its listeners.
fn dispatch_message(target: &JsObject, data: JsValue, context: &mut Context) {
    let Ok(dom) = crate::dom_events::dom(context) else {
        return;
    };
    let class = dom.message_event.to_js_object();
    let Ok(event) = crate::dom_events::new_event_of(context, &class, "message", &[]) else {
        return;
    };
    crate::dom_events::set_event_field(&event, "data", data);
    deliver_event(
        target,
        &event,
        js_string!("onmessage"),
        js_string!("__listeners"),
        context,
    );
}

/// A plain `Event` of type `error` on the `Worker` `target`, heard by its `onerror` and its
/// `error` listeners (what Chromium fires when the script did not load; Electron 39.8.10).
fn dispatch_error(target: &JsObject, context: &mut Context) {
    let Ok(event) = crate::dom_events::new_event(context, "error") else {
        return;
    };
    deliver_event(
        target,
        &event,
        js_string!("onerror"),
        js_string!("__error_listeners"),
        context,
    );
}

// ─── The worker's thread ────────────────────────────────────────────────────────────────────

/// What a page says to its worker.
enum ToWorker {
    Message(Cloned),
    Wake,
    Terminate,
}

/// What a worker says to its page.
pub(crate) enum FromWorker {
    Message(Cloned),
    Console(Level, String),
    /// A hosted worker needs a script fetched through the page's [`crate::WorkerHost`]: a
    /// module's dependency (`SameOrigin`), or what `importScripts()` asks for (`Classic`).
    FetchScript(
        url::Url,
        crate::WorkerScriptKind,
        Sender<Result<String, String>>,
    ),
    /// The script never came (a failed fetch): the page's `Worker` hears an `error` event.
    Failed(String),
    Closed,
}

/// What a page and its worker's thread both see.
pub(crate) struct Progress {
    /// Work the worker has not finished with yet: its own script, counted from the moment it is
    /// made, and every message sent to it.
    pending: AtomicUsize,
    /// When the worker's next timer is due, in milliseconds since the Unix epoch; 0 for none.
    next_timer: AtomicU64,
    /// The page terminated the worker: a script still on its way is dropped when it arrives.
    cancelled: std::sync::atomic::AtomicBool,
}

impl Progress {
    /// A worker's progress as it is made: its script still to run.
    fn starting() -> Self {
        Self {
            pending: AtomicUsize::new(1),
            next_timer: AtomicU64::new(0),
            cancelled: std::sync::atomic::AtomicBool::new(false),
        }
    }
}

/// The worker's script, counted in [`Progress::pending`] until it has run and what it sent is on
/// its way — or the worker ends before then. A page waiting on a worker that has not been sent
/// anything yet still hears what its script posts.
struct Startup<'a>(&'a Progress);

impl Drop for Startup<'_> {
    fn drop(&mut self) {
        self.0.pending.fetch_sub(1, Ordering::SeqCst);
    }
}

fn epoch_ms() -> f64 {
    web_time::SystemTime::now()
        .duration_since(web_time::UNIX_EPOCH)
        .map_or(0., |d| d.as_secs_f64() * 1000.)
}

/// How big a worker thread's stack is: the bundles plugins ship are parsed on it.
const WORKER_STACK: usize = 16 * 1024 * 1024;

/// What a worker's realm is granted, as its page's embedder set it for the page's workers.
#[derive(Clone)]
struct Grant {
    bindings: crate::node::Bindings,
    permissions: crate::Permissions,
    #[cfg(feature = "code-cache")]
    code_cache_protection: crate::code_cache::Protection,
    #[cfg(feature = "native-http")]
    trusted: Vec<Vec<u8>>,
    proxy: Option<crate::network::proxy::Source>,
    /// Whether the worker has Node: see [`crate::Runtime::set_workers_node`]. A worker without
    /// it is granted no file and no `file:` module, and resolves modules as the web does.
    node: bool,
    /// Whether `file:` modules are refused in the worker.
    local_refused: bool,
    /// What the host sets the worker's realm up with: see [`crate::Runtime::set_worker_setup`].
    setup: Option<crate::WorkerSetup>,
    /// The cookie jar shared with the page that started the worker.
    cookie_jar: Option<Arc<dyn crate::browser_net::CookieJar>>,
    /// The transport of the page that started the worker, which carries the worker's HTTP hops
    /// too: see [`crate::Runtime::set_transport`].
    transport: Option<Arc<dyn crate::transport::Transport>>,
    filter: Option<Arc<dyn crate::browser_net::RequestFilter>>,
    /// The `blob:` URL store shared with the page that started the worker.
    blobs: crate::blob::BlobStore,
    /// The `BroadcastChannel` hub shared with the page that started the worker.
    broadcast: crate::messaging::BroadcastHub,
}

/// How a worker fetches the scripts it imports beyond its own (`app://`, `http://`,
/// `https://`): a module's dependencies, `importScripts()`'s.
enum ModuleFetch {
    /// It cannot (local `file:`, `blob:`, `data:` workers).
    None,
    /// Delegate every fetch to the page's [`crate::WorkerHost`].
    Hosted,
    /// Standalone CLI mode: fetch same-origin `http:`/`https:` scripts directly via `fetch`.
    Remote(String),
}

type FetchBell = (Mutex<bool>, Condvar);
type FetchReply = (String, Option<Result<String, String>>);

#[derive(Clone, Default, boa_heap::Trace)]
struct FetchSlot(#[boa_heap(ignore)] Rc<RefCell<FetchReply>>);

/// What a worker fetches the scripts it imports with: its way of fetching, whether its page has
/// a host hook, the page's origin (when hosted), its way to its page, its grant, and whether its
/// page let go of it.
pub(crate) struct Fetcher {
    mode: ModuleFetch,
    hosted: bool,
    page_origin: Option<String>,
    out: Outbox,
    grant: Grant,
    progress: Arc<Progress>,
    /// Lazily initialized fetch runtime reused across a burst of remote fetches, dropped once
    /// the turn settles so idle workers keep no extra runtime or reactor thread.
    remote_client: RefCell<Option<(Runtime, Arc<FetchBell>)>>,
}

impl Fetcher {
    fn release_client(&self) {
        self.remote_client.borrow_mut().take();
    }

    /// Fetches a same-origin ES module dependency at `url`, waited for.
    fn fetch_module(&self, url: &url::Url) -> Result<String, String> {
        match &self.mode {
            ModuleFetch::None => Err(format!("'{url}' cannot be fetched by this worker")),
            ModuleFetch::Hosted => self.ask_host(url, crate::WorkerScriptKind::SameOrigin),
            ModuleFetch::Remote(origin) => {
                self.fetch_remote(url, Some(origin)).map(|(text, _)| text)
            }
        }
    }

    /// Fetches a classic script for `importScripts(url)`: never reads `file:` (Verve's worker
    /// confinement rule), and allows cross-origin `http(s):` when the worker has outbound network
    /// permission for that host.
    pub(crate) fn fetch_classic(&self, url: &url::Url) -> Result<String, String> {
        if url.scheme() == "file" {
            return Err(format!("'{url}' cannot be loaded via importScripts"));
        }
        let http = matches!(url.scheme(), "http" | "https");
        if self.hosted {
            if http {
                let same_origin = self.page_origin.as_deref().is_some_and(|origin| {
                    origin != "null" && url.origin().ascii_serialization() == origin
                });
                if !same_origin {
                    let allowed = url.host_str().zip(url.port_or_known_default()).is_some_and(
                        |(host, port)| self.grant.permissions.allows_outbound(host, port),
                    );
                    if !allowed {
                        return Err(format!(
                            "cross-origin script '{url}' is not permitted for this worker"
                        ));
                    }
                }
            }
            return self.ask_host(url, crate::WorkerScriptKind::Classic);
        }
        if http
            && let (Some(host), Some(port)) = (url.host_str(), url.port_or_known_default())
            && self.grant.permissions.allows_outbound(host, port)
        {
            return self.fetch_remote(url, None).map(|(text, _)| text);
        }
        Err(format!("'{url}' cannot be fetched by this worker"))
    }

    /// Fetches an `http:`/`https:` script or ES module via native `fetch_internal` + condvar
    /// waker (no JS `eval`, no 5 ms polling), honoring permissions, CAs, proxy, cookies,
    /// transport, and same-origin redirect rules.
    fn fetch_remote(
        &self,
        url: &url::Url,
        expected_origin: Option<&str>,
    ) -> Result<(String, Option<url::Url>), String> {
        if let Some(origin) = expected_origin
            && url.origin().ascii_serialization() != origin
        {
            return Err(format!(
                "cross-origin module '{url}' cannot be loaded from '{origin}'"
            ));
        }
        let mut client = self.remote_client.borrow_mut();
        let outcome = (|| {
            let (rt, bell) = client.get_or_insert_with(|| {
                let mut rt = Runtime::with_bindings(self.grant.bindings);
                apply_grant_network(&mut rt, &self.grant);
                let bell = Arc::new(FetchBell::default());
                let ring = Arc::clone(&bell);
                rt.set_waker(Some(Arc::new(move || {
                    if let Ok(mut rung) = ring.0.lock() {
                        *rung = true;
                        ring.1.notify_one();
                    }
                })));
                (rt, bell)
            });
            let slot = FetchSlot::default();
            let cx = rt.context();
            let u = js_text(url.as_str());
            let mut how = InternalFetch::of_realm(cx);
            how.resource_type = crate::browser_net::ResourceType::Script;
            let p = fetch_internal(cx, &u, &JsValue::undefined(), how);
            when(cx, p.into(), slot.clone(), on_fetch_res, set_fetch_err)
                .map_err(|e| e.to_string())?;
            let deadline = Instant::now() + Duration::from_secs(30);
            loop {
                if self.progress.cancelled.load(Ordering::SeqCst) {
                    return Err("worker terminated".to_owned());
                }
                rt.run_due();
                rt.run_microtasks();
                let mut st = slot.0.borrow_mut();
                if let Some(done) = st.1.take() {
                    return done.map(|body| (std::mem::take(&mut st.0), body));
                }
                drop(st);
                let Some(left) = deadline.checked_duration_since(Instant::now()) else {
                    return Err(format!("timed out fetching '{url}'"));
                };
                let nap = left.min(Duration::from_millis(20));
                if let Ok(rung) = bell.0.lock()
                    && let Ok((mut rung, _)) = bell.1.wait_timeout_while(rung, nap, |r| !*r)
                {
                    *rung = false;
                }
            }
        })();
        let (final_url, body) = outcome.inspect_err(|_| *client = None)?;
        let parsed = url::Url::parse(&final_url).ok();
        if let (Some(origin), Some(p)) = (expected_origin, &parsed)
            && p.origin().ascii_serialization() != origin
        {
            return Err(format!(
                "the script was redirected to '{p}', which is of another origin"
            ));
        }
        Ok((body, parsed))
    }

    fn ask_host(&self, url: &url::Url, kind: crate::WorkerScriptKind) -> Result<String, String> {
        let (reply_tx, reply_rx) = mpsc::channel();
        self.out
            .send(FromWorker::FetchScript(url.clone(), kind, reply_tx))
            .map_err(|_| "the page is gone".to_owned())?;
        loop {
            if self.progress.cancelled.load(Ordering::SeqCst) {
                return Err("worker terminated".to_owned());
            }
            match reply_rx.recv_timeout(Duration::from_millis(20)) {
                Ok(fetched) => return fetched,
                Err(RecvTimeoutError::Disconnected) => return Err("the page is gone".to_owned()),
                Err(RecvTimeoutError::Timeout) => {}
            }
        }
    }
}

/// What a worker starts with: its name, its script and where it came from, and its grant.
struct Launch {
    name: String,
    script: String,
    /// When `Some`, the worker thread fetches its own entry script over `http:`/`https:` before
    /// evaluating it (standalone mode with no [`crate::WorkerHost`]).
    remote_entry: Option<url::Url>,
    url: String,
    module: bool,
    module_fetch: ModuleFetch,
    hosted: bool,
    page_origin: Option<String>,
    grant: Grant,
    /// The page's waker, told whenever the worker sends it something.
    wake: Arc<crate::WakeSlot>,
    /// Weak reference back to the worker's own `ToWorker` sender so cross-isolate events
    /// (`BroadcastChannel`, remote `MessagePort`) can wake a sleeping worker without preventing
    /// clean disconnect when the page drops the worker.
    self_wake: std::sync::Weak<std::sync::Mutex<Sender<ToWorker>>>,
}

fn on_fetch_res(slot: &FetchSlot, res: JsValue, cx: &mut Context) -> JsResult<JsValue> {
    let final_url = match get(&res, "url", cx)? {
        v if v.is_null_or_undefined() => String::new(),
        v => v.to_string(cx)?.to_std_string_escaped(),
    };
    if !get(&res, "ok", cx)?.to_boolean() {
        let status = get(&res, "status", cx)?.as_number().unwrap_or(0.) as u16;
        slot.0.borrow_mut().1 = Some(Err(format!("HTTP status {status} fetching '{final_url}'")));
        return Ok(JsValue::undefined());
    }
    slot.0.borrow_mut().0 = final_url;
    let text = invoke(&res, "text", &[], cx)?;
    when(
        cx,
        text,
        slot.clone(),
        |slot, body, cx| {
            slot.0.borrow_mut().1 = Some(Ok(body.to_string(cx)?.to_std_string_escaped()));
            Ok(JsValue::undefined())
        },
        set_fetch_err,
    )?;
    Ok(JsValue::undefined())
}

fn set_fetch_err(slot: &FetchSlot, err: JsValue, cx: &mut Context) -> JsResult<JsValue> {
    let msg = err
        .as_object()
        .and_then(|o| o.get(js_string!("message"), cx).ok())
        .filter(|m| m.to_boolean())
        .unwrap_or(err)
        .to_string(cx)
        .map_or_else(|_| "fetch failed".to_owned(), |s| s.to_std_string_escaped());
    slot.0.borrow_mut().1 = Some(Err(msg));
    Ok(JsValue::undefined())
}

/// Installs the ESM `ModuleSource` hook for a hosted or standalone remote module worker, caching
/// every lookup (success or failure) so each dependency URL is fetched at most once.
fn install_worker_module_source(
    runtime: &mut Runtime,
    entry_url: &str,
    entry_source: &str,
    fetcher: Rc<Fetcher>,
) {
    use std::collections::HashMap;

    if matches!(fetcher.mode, ModuleFetch::None) {
        return;
    }
    let cache: Rc<RefCell<HashMap<String, Option<Rc<str>>>>> = Rc::default();
    cache
        .borrow_mut()
        .insert(entry_url.to_owned(), Some(Rc::from(entry_source)));
    runtime.set_module_source(Some(Rc::new(move |dep: &url::Url| {
        let key = dep.as_str();
        if let Some(cached) = cache.borrow().get(key) {
            return cached.clone();
        }
        let fetched = fetcher.fetch_module(dep).ok().map(Rc::from);
        cache.borrow_mut().insert(key.to_owned(), fetched.clone());
        fetched
    })));
}

/// A worker's life, on its thread: the script run, then every message heard and every timer
/// fired as they come, until its page lets go of it, terminates it, or it closes itself.
fn worker_thread(
    launch: Launch,
    inbox: Receiver<ToWorker>,
    out: Sender<FromWorker>,
    progress: Arc<Progress>,
) {
    let Launch {
        name,
        mut script,
        remote_entry,
        mut url,
        module,
        module_fetch,
        hosted,
        page_origin,
        grant,
        wake,
        self_wake,
    } = launch;
    let out = Outbox { out, wake };
    let startup = Startup(&progress);
    let fetcher = Rc::new(Fetcher {
        mode: module_fetch,
        hosted,
        page_origin,
        out: out.clone(),
        grant: grant.clone(),
        progress: Arc::clone(&progress),
        remote_client: RefCell::new(None),
    });
    if let Some(entry_url) = remote_entry {
        let origin = entry_url.origin().ascii_serialization();
        match fetcher.fetch_remote(&entry_url, Some(&origin)) {
            Ok((text, final_url)) => {
                script = text;
                if let Some(final_url) = final_url {
                    url = final_url.to_string();
                }
            }
            Err(reason) => {
                if !progress.cancelled.load(Ordering::SeqCst) {
                    let _ = out.send(FromWorker::Failed(reason));
                    let _ = out.send(FromWorker::Closed);
                }
                return;
            }
        }
    }
    let setup = grant.setup;
    let mut runtime = match worker_runtime(&name, grant) {
        Ok(runtime) => runtime,
        Err(error) => {
            let _ = out.send(FromWorker::Console(
                Level::Error,
                format!("Uncaught (in worker) {error}"),
            ));
            let _ = out.send(FromWorker::Closed);
            return;
        }
    };
    struct UnregisterBroadcast(crate::messaging::BroadcastHub, u64);
    impl Drop for UnregisterBroadcast {
        fn drop(&mut self) {
            self.0.unregister_isolate(self.1);
        }
    }
    let _unregister_broadcast = {
        let state = shared(runtime.context());
        UnregisterBroadcast(state.broadcast.borrow().clone(), state.isolate_id)
    };
    runtime.set_waker(Some(Arc::new(move || {
        if let Some(tx) = self_wake.upgrade()
            && let Ok(tx) = tx.lock()
        {
            let _ = tx.send(ToWorker::Wake);
        }
    })));
    let base = url::Url::parse(&url).ok();
    let opaque_id = base
        .as_ref()
        .filter(|p| p.scheme() == "blob")
        .and_then(
            |p| match shared(runtime.context()).blobs.borrow().origin(p.as_str()) {
                Some(crate::origin::OriginValue::Opaque(id)) => Some(id),
                _ => None,
            },
        )
        .unwrap_or_else(crate::origin::fresh_opaque_id);
    if let Some(port) = shared(runtime.context()).port.borrow_mut().as_mut() {
        port.scope = scope::Scope {
            base: base.clone(),
            module,
            fetcher: Some(Rc::clone(&fetcher)),
            opaque_id,
        };
    }
    if let Some(setup) = setup
        && let Err(e) = setup(&mut runtime, base.as_ref())
    {
        let _ = out.send(FromWorker::Console(Level::Error, format!("[worker] {e}")));
    }
    if module {
        install_worker_module_source(&mut runtime, &url, &script, Rc::clone(&fetcher));
    }
    let evaluated = if module {
        runtime
            .load_esm(std::path::Path::new(&url), &script)
            .map(|promise| {
                let unloaded = matches!(
                    promise.state(),
                    boa_engine::builtins::promise::PromiseState::Rejected(_)
                );
                let rejected = function(runtime.context(), "", 1, |_, args, cx| {
                    crate::report(cx, &JsError::from_opaque(arg(args, 0)));
                    Ok(JsValue::undefined())
                });
                let _ = promise.then(
                    None,
                    boa_engine::object::builtins::JsFunction::from_object(rejected),
                    runtime.context(),
                );
                unloaded
            })
    } else {
        runtime
            .context()
            .eval(boa_engine::Source::from_bytes(&script).with_path(std::path::Path::new(&url)))
            .map(|_| false)
            .map_err(|error| crate::describe(runtime.context(), &error))
    };
    runtime.run_microtasks();
    fetcher.release_client();
    if let Err(e) = &evaluated {
        let _ = out.send(FromWorker::Console(
            Level::Error,
            format!("[worker] Uncaught {e}"),
        ));
    }
    if !flush(&mut runtime, &out, &progress) {
        return;
    }
    // A module that did not load (a graph that failed to resolve or to link, a static import of
    // what the worker may not have) or threw as it ran is heard by its page as an `error`
    // event, as Chromium's `Worker` does. The worker stays, as one whose script threw does.
    if module && !matches!(evaluated, Ok(false)) {
        let _ = out.send(FromWorker::Failed("the module did not run".to_owned()));
    }
    drop(startup);
    loop {
        // Asleep until a message comes or a timer is due — a worker with workers of its own
        // looks in on them now and then.
        let first = match runtime.next_due() {
            Some(due) => match inbox.recv_timeout(Duration::from_secs_f64(
                (due - runtime.now()).max(0.) / 1000.,
            )) {
                Ok(message) => Some(message),
                Err(RecvTimeoutError::Timeout) => None,
                Err(RecvTimeoutError::Disconnected) => return,
            },
            None => match inbox.recv() {
                Ok(message) => Some(message),
                Err(_) => return,
            },
        };
        let messages: Vec<_> = first.into_iter().chain(inbox.try_iter()).collect();
        for message in messages {
            match message {
                ToWorker::Terminate => return,
                ToWorker::Wake => {}
                ToWorker::Message(cloned) => {
                    match cloned.to_value(runtime.context()) {
                        Ok(data) => dispatch_message(
                            &runtime.context().global_object(),
                            data,
                            runtime.context(),
                        ),
                        Err(error) => crate::report(runtime.context(), &error),
                    }
                    runtime.run_microtasks();
                    let open = flush(&mut runtime, &out, &progress);
                    progress.pending.fetch_sub(1, Ordering::SeqCst);
                    if !open {
                        return;
                    }
                }
            }
        }
        runtime.run_workers();
        runtime.run_due();
        runtime.run_microtasks();
        fetcher.release_client();
        if !flush(&mut runtime, &out, &progress) {
            return;
        }
    }
}

/// The worker's way to its page: every send wakes the page's host.
#[derive(Clone)]
struct Outbox {
    out: Sender<FromWorker>,
    wake: Arc<crate::WakeSlot>,
}

impl Outbox {
    fn send(&self, event: FromWorker) -> Result<(), mpsc::SendError<FromWorker>> {
        let sent = self.out.send(event);
        self.wake.wake();
        sent
    }
}

/// What the worker sent and wrote since it last looked, sent to its page, and when its next
/// timer is due. Answers whether it is still open.
fn flush(runtime: &mut Runtime, out: &Outbox, progress: &Progress) -> bool {
    for line in runtime.take_console() {
        let _ = out.send(FromWorker::Console(
            line.level,
            format!("[worker] {}", line.text),
        ));
    }
    let (outbox, closed) = shared(runtime.context())
        .port
        .borrow_mut()
        .as_mut()
        .map(|p| (std::mem::take(&mut p.outbox), p.closed))
        .unwrap_or_default();
    for cloned in outbox {
        let _ = out.send(FromWorker::Message(cloned));
    }
    let busy = is_working(runtime.context(), Duration::from_secs(3600))
        || crate::network::active(runtime.context())
        || crate::messaging::active(runtime.context());
    let next = if busy {
        epoch_ms() as u64
    } else {
        runtime
            .next_due()
            .map_or(0, |due| (epoch_ms() + (due - runtime.now()).max(0.)) as u64)
    };
    progress.next_timer.store(next, Ordering::SeqCst);
    if closed {
        let _ = out.send(FromWorker::Closed);
    }
    !closed
}

// ─── The page's side ────────────────────────────────────────────────────────────────────────

/// The script a worker was made from: what a `blob:` address stands for, or a `data:` one.
/// A `file:` script goes through [`local_script`].
fn script_of(url: &str, context: &Context) -> Option<String> {
    if let Some(bytes) = shared(context).blobs.borrow().bytes(url) {
        return Some(String::from_utf8_lossy(&bytes).into_owned());
    }
    let parsed = url::Url::parse(url).ok()?;
    let (_, bytes) = crate::encoding::data_url(&parsed).ok()?;
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

/// The script of an address that is in hand: a `file:` one is read after the read permission is
/// checked (a denied read throws `ERR_ACCESS_DENIED`, as the permission model does everywhere),
/// `blob:` and `data:` ones are decoded. A script that cannot be had is not a throw: the
/// `Worker` hears an `error` event, as Chromium's does (Electron 39.8.10).
fn local_script(parsed: &url::Url, key: &str, context: &mut Context) -> JsResult<Script> {
    let text = if parsed.scheme() == "file" {
        let Ok(path) = crate::esm_resolve::file_path(parsed) else {
            return Ok(Script::Refused(format!(
                "'{parsed}' is no path of this machine"
            )));
        };
        // A `file:` page without Node starts its workers as it loads its own scripts, and the
        // origin rule has decided; any other realm (a worker's own workers included) is held
        // to its grants.
        if !shared(context).esm.loads_local_unchecked() {
            crate::permission::read(context, &path)?;
        }
        crate::fs::sys::read_to_string(&crate::vfs::View::of(context), &path).ok()
    } else {
        script_of(key, context)
    };
    Ok(text.map_or_else(
        || Script::Refused(format!("the script at '{parsed}' cannot be read")),
        Script::Text,
    ))
}

/// The page's `Worker` hears that its script never came, and that the worker is over; one the
/// page terminated meanwhile hears nothing.
fn tell_failure(out: &Outbox, progress: &Progress, reason: &str) {
    progress.pending.fetch_sub(1, Ordering::SeqCst);
    if progress.cancelled.load(Ordering::SeqCst) {
        return;
    }
    let _ = out.send(FromWorker::Failed(reason.to_owned()));
    let _ = out.send(FromWorker::Closed);
}

/// A worker whose thread is not running yet: the thread starts when its script is in hand, and
/// not at all if the page terminated the worker first.
struct Start {
    launch: Launch,
    inbox: Receiver<ToWorker>,
    out: Sender<FromWorker>,
    progress: Arc<Progress>,
}

impl Start {
    /// Starts the thread with `script`; a worker the page already terminated never runs. A
    /// thread that cannot be had is a script that did not come: the `Worker` hears an `error`.
    fn run(self, script: String, final_url: Option<url::Url>) {
        let Self {
            mut launch,
            inbox,
            out,
            progress,
        } = self;
        if progress.cancelled.load(Ordering::SeqCst) {
            return;
        }
        launch.script = script;
        if let Some(final_url) = final_url {
            launch.url = final_url.to_string();
        }
        let thread_name = if launch.name.is_empty() {
            "worker".to_owned()
        } else {
            format!("worker {}", launch.name)
        };
        let failed = Outbox {
            out: out.clone(),
            wake: launch.wake.clone(),
        };
        let counted = Arc::clone(&progress);
        let spawned = std::thread::Builder::new()
            .name(thread_name)
            .stack_size(WORKER_STACK)
            .spawn(move || {
                crate::set_thread_stack(WORKER_STACK);
                worker_thread(launch, inbox, out, progress)
            });
        if let Err(error) = spawned {
            tell_failure(
                &failed,
                &counted,
                &format!("no thread to run it on ({error})"),
            );
        }
    }

    /// Starts the thread to fetch `address` over `http:`/`https:` and run it.
    fn run_remote(mut self, address: url::Url) {
        self.launch.remote_entry = Some(address);
        self.run(String::new(), None);
    }

    /// The script did not come: the page's `Worker` gets an `error` event and nothing runs.
    fn fail(self, reason: &str) {
        tell_failure(
            &Outbox {
                out: self.out,
                wake: self.launch.wake,
            },
            &self.progress,
            reason,
        );
    }
}

/// Where a worker's script comes from.
enum Script {
    /// In hand: a `blob:` or `data:` address, or a file read now.
    Text(String),
    /// At the host's own address (`app://`, `https://`): fetched through its hook, later.
    Hosted(url::Url, crate::WorkerSource),
    /// Standalone mode (no host hook): fetched over `http:`/`https:` on the worker thread.
    Remote(url::Url),
    /// Never fetched: the worker's `error` event says why, the way Chromium's does for a script
    /// that cannot be had (a `file:` page asking for a web address).
    Refused(String),
}

/// A `SecurityError` as Chromium words it for a script of another origin than the page's.
fn cross_origin(script: &str, origin: &str, context: &mut Context) -> JsError {
    crate::dom_events::dom_exception_error(
        context,
        &format!(
            "Failed to construct 'Worker': Script at '{script}' cannot be accessed from origin '{origin}'."
        ),
        "SecurityError",
    )
}

/// What `url` asks for, as the page at `document` has it. Chromium throws at once for what the
/// page may never load (`SecurityError`), and the host decides what an origin is and which are
/// the same: its own schemes are standard or opaque. A page with no address, or no host hook
/// (`verve run`), takes only what is in hand: `blob:`, `data:` and `file:` addresses.
fn resolve_script(url: &str, context: &mut Context) -> JsResult<(Script, Option<url::Url>)> {
    let host = shared(context).worker_host.borrow().clone();
    let document = host.as_ref().and_then(|host| (host.document)());
    let parsed = match &document {
        Some(base) => base.join(url).map_err(|_| {
            crate::dom_events::dom_exception_error(
                context,
                &format!("Failed to construct 'Worker': '{url}' is not a valid URL."),
                "SyntaxError",
            )
        })?,
        None => match url::Url::parse(url) {
            Ok(parsed) => parsed,
            Err(_) => {
                return match script_of(url, context) {
                    Some(text) => Ok((Script::Text(text), None)),
                    None => Err(not_a_script(url)),
                };
            }
        },
    };
    let scheme = parsed.scheme().to_owned();
    // A `blob:` address is found by the text it was made with.
    let key = if url::Url::parse(url).is_ok() {
        url
    } else {
        parsed.as_str()
    };
    if matches!(scheme.as_str(), "data" | "blob") {
        return Ok((local_script(&parsed, key, context)?, Some(parsed)));
    }
    let (Some(host), Some(document)) = (host, document) else {
        // No host to fetch from: a file only past the permission (never where local files are
        // refused), or an `http:`/`https:` script fetched under the worker's network permissions.
        if scheme == "file" {
            if shared(context).esm.refuses_local() {
                // Chromium's `SecurityError` for a script of another origin, which a worker of a
                // page that is not a local one cannot be said to have (Electron 39.8.10).
                return Err(cross_origin(parsed.as_str(), "null", context));
            }
            return Ok((local_script(&parsed, key, context)?, Some(parsed)));
        }
        if matches!(scheme.as_str(), "http" | "https")
            && let (Some(host), Some(port)) = (parsed.host_str(), parsed.port_or_known_default())
            && grant_of(context).permissions.allows_outbound(host, port)
        {
            return Ok((Script::Remote(parsed.clone()), Some(parsed)));
        }
        return Err(not_a_script(url));
    };
    let page_origin = (host.origin)(&document);
    if scheme == "file" {
        if document.scheme() != "file" {
            return Err(cross_origin(parsed.as_str(), &page_origin, context));
        }
        return Ok((local_script(&parsed, key, context)?, Some(parsed)));
    }
    if document.scheme() == "file" {
        let reason = format!("a page of a file cannot load the script at '{parsed}'");
        return Ok((Script::Refused(reason), Some(parsed)));
    }
    if page_origin == "null" || (host.origin)(&parsed) != page_origin {
        return Err(cross_origin(parsed.as_str(), &page_origin, context));
    }
    Ok((Script::Hosted(parsed.clone(), host.source), Some(parsed)))
}

fn not_a_script(url: &str) -> JsError {
    type_error(format!(
        "Worker: '{url}' is not a script here — a blob: or data: address is"
    ))
}

/// What the page grants the workers it starts, as its embedder set it.
fn grant_of(context: &Context) -> Grant {
    let state = shared(context);
    let network = state.network.borrow();
    // The network is what the embedder granted workers; the disk and workers are the page's
    // own, so a worker is no way around them — and a worker without Node has no disk at all,
    // whatever the page's realm keeps for its preload.
    let node = state.bindings.process.is_some() && state.workers_node.get();
    let disk = |access: &crate::FsAccess| {
        if node {
            access.clone()
        } else {
            crate::FsAccess::Only(Vec::new())
        }
    };
    Grant {
        bindings: state.bindings,
        permissions: crate::Permissions {
            fs_read: disk(&network.permissions.fs_read),
            fs_write: disk(&network.permissions.fs_write),
            worker: network.permissions.worker,
            addon: node && network.permissions.addon,
            ..network.worker_permissions.clone()
        },
        node,
        // A worker is as local as its page, and a page that never said is not.
        local_refused: state.esm.refuses_local() || (!node && !state.esm.local_stated()),
        #[cfg(feature = "code-cache")]
        code_cache_protection: state.code_cache_protection.borrow().clone(),
        setup: state.worker_setup.get(),
        cookie_jar: state.browser.borrow().jar.clone(),
        transport: state.browser.borrow().transport.clone(),
        filter: state.browser.borrow().filter.clone(),
        blobs: state.blobs.borrow().clone(),
        broadcast: state.broadcast.borrow().clone(),
        #[cfg(feature = "native-http")]
        trusted: network.trusted.clone(),
        proxy: network.proxy.clone(),
    }
}

/// The `Worker` object the page holds: listener lists, `onmessage`, `onerror` and its id.
fn worker_object(this: &JsValue, id: u32, context: &mut Context) -> JsResult<JsObject> {
    let proto = context.intrinsics().constructors().object().prototype();
    let object = JsObject::with_object_proto_in(proto, context.heap_mut());
    if let Some(constructor) = this.as_object() {
        let prototype = constructor.get(js_string!("prototype"), context)?;
        object.set_prototype_in(prototype.as_object(), context.heap_mut());
    }
    let hidden = |value: JsValue, writable: bool| {
        PropertyDescriptor::builder()
            .value(value)
            .writable(writable)
            .enumerable(false)
            .configurable(writable)
    };
    for key in [js_string!("__listeners"), js_string!("__error_listeners")] {
        let list = JsArray::new(context)?;
        object.define_property_or_throw(key, hidden(list.into(), true), context)?;
    }
    object.set(js_string!("onmessage"), JsValue::null(), false, context)?;
    object.set(js_string!("onerror"), JsValue::null(), false, context)?;
    object.define_property_or_throw(js_string!("__worker"), hidden(id.into(), false), context)?;
    Ok(object)
}

/// `new Worker(url, { type, name })`.
fn construct_worker(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    crate::permission::worker(context)?;
    let url = arg(args, 0).to_string(context)?.to_std_string_escaped();
    let options = arg(args, 1);
    let kind = crate::native::get(&options, "type", context)?;
    let module = !kind.is_undefined() && crate::native::text_of(&kind, context)? == "module";
    if !kind.is_undefined() && !module && crate::native::text_of(&kind, context)? != "classic" {
        return Err(type_error("Worker type must be classic or module"));
    }
    let (script, absolute) = resolve_script(&url, context)?;
    let name_val = get(&options, "name", context)?;
    let name = if name_val.is_undefined() {
        String::new()
    } else {
        name_val.to_string(context)?.to_std_string_escaped()
    };
    let (to, inbox) = mpsc::channel();
    let to = Arc::new(Mutex::new(to));
    let self_wake = Arc::downgrade(&to);
    let (out, from) = mpsc::channel();
    let progress = Arc::new(Progress::starting());
    // What names the script in a stack trace, and what a module worker's imports start from: the
    // address the page resolved, and a `file:` module's path.
    let named = match &absolute {
        Some(found) if module && found.scheme() == "file" => crate::esm_resolve::file_path(found)
            .map_or_else(|_| url.clone(), |p| p.to_string_lossy().into_owned()),
        Some(found) => found.to_string(),
        None => url.clone(),
    };
    let module_fetch = match &script {
        Script::Hosted(..) => ModuleFetch::Hosted,
        Script::Remote(addr) => ModuleFetch::Remote(addr.origin().ascii_serialization()),
        _ => ModuleFetch::None,
    };
    let host = shared(context).worker_host.borrow().clone();
    let hosted = host.is_some();
    let page_origin = host.and_then(|h| (h.document)().map(|doc| (h.origin)(&doc)));
    let start = Start {
        launch: Launch {
            name,
            script: String::new(),
            remote_entry: None,
            url: named,
            module,
            module_fetch,
            hosted,
            page_origin,
            grant: grant_of(context),
            wake: shared(context).wake.clone(),
            self_wake,
        },
        inbox,
        out,
        progress: Arc::clone(&progress),
    };
    match script {
        Script::Text(text) => start.run(text, None),
        Script::Hosted(address, source) => source(
            &address,
            crate::WorkerScriptKind::SameOrigin,
            Box::new(move |fetched| match fetched {
                Ok(script) => start.run(script.text, script.url),
                Err(reason) => start.fail(&reason),
            }),
        ),
        Script::Remote(address) => start.run_remote(address),
        Script::Refused(reason) => start.fail(&reason),
    }
    let state = shared(context);
    let id = state.next_timer.get();
    state.next_timer.set(id + 1);
    let object = worker_object(this, id, context)?;
    state.workers.borrow_mut().push(WorkerSlot {
        id,
        object: object.clone(),
        to,
        from,
        heard: VecDeque::new(),
        progress,
        closed: false,
    });
    Ok(object.into())
}

fn worker_id(this: &JsValue, context: &mut Context) -> JsResult<Option<u32>> {
    let Some(object) = this.as_object() else {
        return Ok(None);
    };
    let id = object.get(js_string!("__worker"), context)?;
    Ok(id.as_number().map(|n| n as u32))
}

const WORKER_METHODS: &[(&str, usize, NativeFunctionPointer)] = &[
    // The message copied now, and sent to the worker's thread, which hears it when it can.
    ("postMessage", 2, |this, args, cx| {
        let Some(id) = worker_id(this, cx)? else {
            return Ok(JsValue::undefined());
        };
        let cloned = Cloned::from_value(&arg(args, 0), cx)?;
        let state = shared(cx);
        let workers = state.workers.borrow();
        if let Some(slot) = workers.iter().find(|w| w.id == id && !w.closed) {
            slot.progress.pending.fetch_add(1, Ordering::SeqCst);
            let sent = slot
                .to
                .lock()
                .is_ok_and(|tx| tx.send(ToWorker::Message(cloned)).is_ok());
            if !sent {
                slot.progress.pending.fetch_sub(1, Ordering::SeqCst);
            }
        }
        Ok(JsValue::undefined())
    }),
    ("terminate", 0, |this, _, cx| {
        if let Some(id) = worker_id(this, cx)? {
            let state = shared(cx);
            let mut workers = state.workers.borrow_mut();
            if let Some(slot) = workers.iter().find(|w| w.id == id) {
                slot.progress.cancelled.store(true, Ordering::SeqCst);
                if let Ok(tx) = slot.to.lock() {
                    let _ = tx.send(ToWorker::Terminate);
                }
            }
            workers.retain(|w| w.id != id);
        }
        Ok(JsValue::undefined())
    }),
    ("addEventListener", 2, |this, args, cx| {
        this.as_object()
            .map_or(Ok(JsValue::undefined()), |o| add_listener(&o, args, cx))
    }),
    ("removeEventListener", 2, |this, args, cx| {
        this.as_object()
            .map_or(Ok(JsValue::undefined()), |o| remove_listener(&o, args, cx))
    }),
];

/// What every worker sent since the page last looked, taken off its channel and kept.
fn gather(page: &Context) {
    let state = shared(page);
    let mut workers = state.workers.borrow_mut();
    for slot in workers.iter_mut() {
        while let Ok(event) = slot.from.try_recv() {
            slot.heard.push_back(event);
        }
    }
}

/// What the workers sent, heard by their page: messages by their `Worker` objects, console
/// lines on the page's console. Never waits for a worker — a worker still busy is answered on a
/// later beat — and stops at `deadline`, at least one message heard: what four workers sent in
/// one beat is heard over the next few, rather than all at once in one that holds the window.
/// Answers whether anything was heard.
pub(crate) fn run_workers(page: &mut Context, deadline: Option<Instant>) -> bool {
    gather(page);
    let mut busy = false;
    loop {
        // One event at a time, the workers in turn, so none waits behind another's backlog.
        let next = {
            let state = shared(page);
            let mut workers = state.workers.borrow_mut();
            let hit = workers
                .iter_mut()
                .enumerate()
                .find_map(|(i, s)| s.heard.pop_front().map(|e| (i, s.id, s.object.clone(), e)));
            hit.map(|(i, id, object, event)| {
                let slot = workers.remove(i);
                workers.push(slot);
                (id, object, event)
            })
        };
        let Some((id, object, event)) = next else {
            break;
        };
        busy = true;
        match event {
            FromWorker::Message(cloned) => match cloned.to_value(page) {
                Ok(data) => dispatch_message(&object, data, page),
                Err(error) => crate::report(page, &error),
            },
            FromWorker::Console(level, text) => crate::console_line(page, level, text),
            FromWorker::FetchScript(dep_url, kind, reply_tx) => {
                let host = shared(page).worker_host.borrow().clone();
                let document = host.as_ref().and_then(|h| (h.document)());
                match (host, document) {
                    (Some(host), Some(doc)) => {
                        let page_origin = (host.origin)(&doc);
                        let same_origin_only = kind == crate::WorkerScriptKind::SameOrigin;
                        if same_origin_only
                            && (page_origin == "null" || (host.origin)(&dep_url) != page_origin)
                        {
                            let _ = reply_tx.send(Err(format!(
                                "cross-origin module '{dep_url}' cannot be loaded from '{page_origin}'"
                            )));
                        } else {
                            (host.source)(
                                &dep_url,
                                kind,
                                Box::new(move |fetched| {
                                    let _ = reply_tx.send(fetched.map(|s| s.text));
                                }),
                            );
                        }
                    }
                    _ => {
                        let _ = reply_tx.send(Err("no worker host".to_owned()));
                    }
                }
            }
            FromWorker::Failed(reason) => {
                crate::console_line(
                    page,
                    Level::Error,
                    format!("Failed to load worker script: {reason}"),
                );
                dispatch_error(&object, page);
            }
            FromWorker::Closed => {
                shared(page).workers.borrow_mut().retain(|w| w.id != id);
            }
        }
        if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
            break;
        }
    }
    busy
}

/// How long until a worker has something for its page, in milliseconds from now: now when it
/// has sent something or is working on a message, its next timer otherwise.
///
/// With a waker set (`woken`), a worker busy with a message or waiting for its own timer wakes
/// its page when it has something, so only what was already heard is due now.
pub(crate) fn next_due(page: &Context, woken: bool) -> Option<crate::Millis> {
    gather(page);
    let state = shared(page);
    let workers = state.workers.borrow();
    let now = epoch_ms();
    let mut next: Option<crate::Millis> = None;
    for worker in workers.iter().filter(|w| !w.closed) {
        let due = if !worker.heard.is_empty() {
            Some(0.)
        } else if woken {
            None
        } else if worker.progress.pending.load(Ordering::SeqCst) > 0 {
            Some(0.)
        } else {
            match worker.progress.next_timer.load(Ordering::SeqCst) {
                0 => None,
                at => Some((at as f64 - now).max(0.)),
            }
        };
        next = next.into_iter().chain(due).min_by(f64::total_cmp);
    }
    next
}

/// Whether a worker this realm started is still running: what keeps a process
/// (`verve run`) from exiting.
pub(crate) fn alive(page: &Context) -> bool {
    shared(page).workers.borrow().iter().any(|w| !w.closed)
}

/// Waits, up to `timeout`, until a worker that is working on a message has something for its
/// page. Answers whether one has. For a host on a clock of its own — a test's — that has to
/// let the workers' threads catch up.
///
/// A worker is at work while it has a message or its script to finish, or a timer that falls due
/// before `timeout` is up: a message it answered by arming a timer is not done with yet.
pub(crate) fn wait(page: &Context, timeout: Duration) -> bool {
    let started = Instant::now();
    loop {
        // Whether any worker is at work is read before what it sent is gathered: a worker sends
        // before it stops counting as at work, so one seen idle has already sent all it will.
        let working = is_working(page, timeout.saturating_sub(started.elapsed()));
        gather(page);
        let pending = crate::messaging::has_pending(page)
            || shared(page)
                .workers
                .borrow()
                .iter()
                .any(|w| !w.heard.is_empty());
        if pending {
            return true;
        }
        if !working || started.elapsed() >= timeout {
            return false;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
}

/// Whether some worker has a message or its script to finish, or a timer due within `horizon`.
fn is_working(page: &Context, horizon: Duration) -> bool {
    let until = epoch_ms() + horizon.as_secs_f64() * 1000.;
    shared(page).workers.borrow().iter().any(|w| {
        let at = w.progress.next_timer.load(Ordering::SeqCst);
        w.progress.pending.load(Ordering::SeqCst) > 0 || (at != 0 && at as f64 <= until)
    })
}

pub fn install(context: &mut Context) -> JsResult<()> {
    let realm = context.realm().clone();
    let class: JsObject =
        FunctionObjectBuilder::new(&realm, NativeFunction::from_fn_ptr(construct_worker))
            .name(js_string!("Worker"))
            .length(2)
            .constructor(true)
            .build_in(context.heap_mut())
            .into();
    let proto = context.intrinsics().constructors().object().prototype();
    let prototype = JsObject::with_object_proto_in(proto, context.heap_mut());
    for (name, length, f) in WORKER_METHODS {
        let method = function(context, name, *length, *f);
        prototype.set(JsString::from(*name), method, false, context)?;
    }
    prototype.set(js_string!("constructor"), class.clone(), false, context)?;
    class.define_property_or_throw(
        js_string!("prototype"),
        PropertyDescriptor::builder()
            .value(prototype)
            .writable(false)
            .enumerable(false)
            .configurable(false),
        context,
    )?;
    context.register_global_property(
        js_string!("Worker"),
        class,
        Attribute::WRITABLE | Attribute::CONFIGURABLE,
    )?;
    Ok(())
}
