//! GC-traced per-realm extension state (`RealmBridge`), Chrome Event objects, dual
//! callback/Promise return helpers, `chrome.runtime.lastError`, and JSON/JS value conversion.

use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use boa_heap::Trace;
use serde_json::Value;
use verve::boa_engine::heap::HeapObj;
use verve::boa_engine::object::builtins::{JsArray, JsFunction, JsPromise};
use verve::boa_engine::property::{PropertyDescriptor, PropertyKey};
use verve::boa_engine::{Context, JsData, JsObject, JsResult, JsString, JsValue, js_string};
use verve::native::{self, arg, closure, function, js_text, text_of, type_error};

/// Wrapper allowing plain Rust data to be captured by [`verve::native::closure`] cleanly.
#[derive(Trace)]
pub struct Capture<T: 'static>(#[boa_heap(ignore)] pub T);

use crate::dnr::DnrEngine;
use crate::host::ExtensionHost;
use crate::i18n::I18nCatalog;
use crate::id::ExtensionId;
use crate::ipc::{
    ActionState, AlarmInfo, ContextMenuItem, ExtensionMessage, MessageSender, PortDescriptor,
    PortPacket, RegisteredContentScript,
};
use crate::manifest::Manifest;
use crate::match_pattern::MatchPatternSet;
use crate::sandbox::{ExtensionVfs, SandboxMetrics, SandboxPolicy};
use crate::storage::ExtensionStorage;

/// One scheduled alarm stored inside an extension's alarm registry.
#[derive(Clone, Debug)]
pub struct AlarmEntry {
    pub info: AlarmInfo,
    pub next_fire: Instant,
    pub period: Option<Duration>,
}

/// Action state table (global default + per-tab overrides) for one extension.
#[derive(Clone, Debug, Default)]
pub struct ActionStore {
    pub default_state: ActionState,
    pub per_tab: BTreeMap<u64, ActionState>,
}

impl ActionStore {
    /// Initializes default action state from manifest `action` / `browser_action`.
    pub fn from_manifest(manifest: &Manifest) -> Self {
        let mut default_state = ActionState::default();
        if let Some(action) = &manifest.action {
            if let Some(title) = &action.default_title {
                default_state.title = title.clone();
            }
            if let Some(popup) = &action.default_popup {
                default_state.popup = popup.clone();
            }
        }
        Self {
            default_state,
            per_tab: BTreeMap::new(),
        }
    }

    /// Returns effective state for `tab_id` (falling back to global default).
    pub fn effective(&self, tab_id: Option<u64>) -> ActionState {
        tab_id
            .and_then(|id| self.per_tab.get(&id).cloned())
            .unwrap_or_else(|| self.default_state.clone())
    }

    /// Mutates either the global default or a tab-specific override and returns the new state.
    pub fn update(
        &mut self,
        tab_id: Option<u64>,
        edit: impl FnOnce(&mut ActionState),
    ) -> ActionState {
        match tab_id {
            None => {
                edit(&mut self.default_state);
                self.default_state.clone()
            }
            Some(id) => {
                let entry = self
                    .per_tab
                    .entry(id)
                    .or_insert_with(|| self.default_state.clone());
                edit(entry);
                entry.clone()
            }
        }
    }
}

/// Declarative filter recorded when JS attaches a `chrome.webRequest` listener.
#[derive(Clone, Debug)]
pub struct WebRequestSubscription {
    pub event_name: String,
    pub urls: MatchPatternSet,
    pub types: Vec<String>,
    pub blocking: bool,
    pub listener_index: usize,
}

/// Cross-context message/port/lifecycle router implemented by [`crate::ExtensionManager`].
pub trait MessageRouter: Send + Sync {
    /// Routes a `chrome.runtime.sendMessage` call to the target extension's background/listeners.
    fn send_runtime_message(
        &self,
        target: &ExtensionId,
        sender: MessageSender,
        payload: Value,
    ) -> Result<Value, String>;

    /// Routes a `chrome.tabs.sendMessage` call to a tab's content script world.
    fn send_tab_message(
        &self,
        extension_id: &ExtensionId,
        tab_id: u64,
        sender: MessageSender,
        payload: Value,
    ) -> Result<Value, String>;

    /// Opens a long-lived port connection (`runtime.connect` or `tabs.connect`).
    fn open_port(&self, target_tab: Option<u64>, descriptor: PortDescriptor) -> Result<(), String>;

    /// Sends a packet over an existing port.
    fn post_port_message(&self, packet: PortPacket) -> Result<(), String>;

    /// Requests extension reload (`chrome.runtime.reload`).
    fn reload_extension(&self, extension_id: &ExtensionId);

    /// Returns `true` when this router crosses an out-of-process IPC boundary so callers should
    /// execute `sendMessage` asynchronously without blocking the active JS thread.
    fn is_remote(&self) -> bool {
        false
    }
}

/// Fallback no-op router for standalone sandbox evaluations without a manager.
pub struct NullMessageRouter;

impl MessageRouter for NullMessageRouter {
    fn send_runtime_message(
        &self,
        target: &ExtensionId,
        _sender: MessageSender,
        _payload: Value,
    ) -> Result<Value, String> {
        Err(format!(
            "Could not establish connection. Receiving end for '{target}' does not exist."
        ))
    }

    fn send_tab_message(
        &self,
        _extension_id: &ExtensionId,
        tab_id: u64,
        _sender: MessageSender,
        _payload: Value,
    ) -> Result<Value, String> {
        Err(format!(
            "Could not establish connection. Receiving end does not exist in tab {tab_id}."
        ))
    }

    fn open_port(
        &self,
        _target_tab: Option<u64>,
        _descriptor: PortDescriptor,
    ) -> Result<(), String> {
        Ok(())
    }

    fn post_port_message(&self, _packet: PortPacket) -> Result<(), String> {
        Ok(())
    }

    fn reload_extension(&self, _extension_id: &ExtensionId) {}
}

/// Shared Rust context bound to every JS realm belonging to an extension.
pub struct ExtensionContext {
    pub id: ExtensionId,
    pub manifest: Manifest,
    pub policy: SandboxPolicy,
    pub metrics: Arc<SandboxMetrics>,
    pub vfs: ExtensionVfs,
    pub i18n: Arc<I18nCatalog>,
    pub storage: ExtensionStorage,
    pub dnr: DnrEngine,
    pub host: Arc<dyn ExtensionHost>,
    pub router: Arc<dyn MessageRouter>,
    pub alarms: Arc<Mutex<BTreeMap<String, AlarmEntry>>>,
    pub actions: Arc<Mutex<ActionStore>>,
    pub context_menus: Arc<Mutex<Vec<ContextMenuItem>>>,
    pub dynamic_scripts: Arc<Mutex<Vec<RegisteredContentScript>>>,
    pub web_request: Arc<Mutex<Vec<WebRequestSubscription>>>,
    pub sender: MessageSender,
    /// When `true`, only content-script-safe Chrome APIs (`runtime`, `storage`, `i18n`,
    /// `extension`) are exposed on `chrome`/`browser`.
    pub is_content_script: bool,
    pub next_port_id: Arc<AtomicU64>,
}

impl ExtensionContext {
    /// Creates a content-script-scoped clone pointing at the same live extension stores.
    pub fn for_content_script(&self, policy: SandboxPolicy, sender: MessageSender) -> Arc<Self> {
        Arc::new(Self {
            id: self.id.clone(),
            manifest: self.manifest.clone(),
            policy,
            metrics: Arc::clone(&self.metrics),
            vfs: self.vfs.clone(),
            i18n: Arc::clone(&self.i18n),
            storage: self.storage.clone(),
            dnr: self.dnr.clone(),
            host: Arc::clone(&self.host),
            router: Arc::clone(&self.router),
            alarms: Arc::clone(&self.alarms),
            actions: Arc::clone(&self.actions),
            context_menus: Arc::clone(&self.context_menus),
            dynamic_scripts: Arc::clone(&self.dynamic_scripts),
            web_request: Arc::clone(&self.web_request),
            sender,
            is_content_script: true,
            next_port_id: Arc::clone(&self.next_port_id),
        })
    }

    /// Allocates a globally unique port ID.
    pub fn allocate_port_id(&self) -> u64 {
        self.next_port_id.fetch_add(1, Ordering::Relaxed) + 1
    }

    /// Records a permission check in metrics and returns the gate result.
    pub fn require_api(&self, perm: crate::sandbox::ApiPermission) -> Result<(), String> {
        match self.policy.capabilities.require_api(perm) {
            Ok(()) => {
                self.metrics
                    .api_calls_allowed
                    .fetch_add(1, Ordering::Relaxed);
                Ok(())
            }
            Err(err) => {
                self.metrics
                    .api_calls_denied
                    .fetch_add(1, Ordering::Relaxed);
                Err(err.to_string())
            }
        }
    }

    /// Records a host-permission check in metrics and returns the gate result.
    pub fn require_host(&self, url: &url::Url, tab_id: Option<u64>) -> Result<(), String> {
        match self.policy.capabilities.require_host(url, tab_id) {
            Ok(()) => {
                self.metrics
                    .api_calls_allowed
                    .fetch_add(1, Ordering::Relaxed);
                Ok(())
            }
            Err(err) => {
                self.metrics
                    .host_checks_denied
                    .fetch_add(1, Ordering::Relaxed);
                Err(err.to_string())
            }
        }
    }
}

/// GC-traced state stored in `context.realm().host_defined()` — automatically per-world and
/// collected cleanly when a world is discarded.
///
/// Mutate `events` and `ports` exclusively via [`with_bridge_mut`] (`Realm::host_defined_mut`),
/// which invokes Boa's generational GC write barrier (`mark_dirty`) so nursery `HeapObj` edges
/// inserted into an old-generation realm are traced and forwarded across minor GC cycles.
#[derive(Trace, JsData)]
pub struct RealmBridge {
    #[boa_heap(ignore)]
    pub ext: Arc<ExtensionContext>,
    /// Event name (e.g. `"runtime.onMessage"`) -> registered JS listener functions.
    pub events: HashMap<String, Vec<HeapObj>>,
    /// Open `Port` JS objects keyed by `port_id`.
    pub ports: HashMap<u64, HeapObj>,
    /// Current `chrome.runtime.lastError` message (scoped to callback invocations).
    #[boa_heap(ignore)]
    pub last_error: Option<String>,
}

impl RealmBridge {
    /// Installs a [`RealmBridge`] into the currently entered realm.
    pub fn attach(context: &mut Context, ext: Arc<ExtensionContext>) {
        let bridge = Self {
            ext,
            events: HashMap::new(),
            ports: HashMap::new(),
            last_error: None,
        };
        context.realm().host_defined_mut().insert(bridge);
    }
}

/// Retrieves the active realm's [`ExtensionContext`].
pub fn current_ext(context: &Context) -> JsResult<Arc<ExtensionContext>> {
    context
        .realm()
        .host_defined()
        .get::<RealmBridge>()
        .map(|b| Arc::clone(&b.ext))
        .ok_or_else(|| type_error("Chrome extension API called outside an extension realm."))
}

/// Executes a closure with read-only access to the current realm's [`RealmBridge`].
pub fn with_bridge<R>(context: &Context, f: impl FnOnce(&RealmBridge) -> R) -> Option<R> {
    let host = context.realm().host_defined();
    host.get::<RealmBridge>().map(f)
}

/// Executes a closure with mutable access to the current realm's [`RealmBridge`], triggering
/// Boa's generational GC write barrier (`Realm::host_defined_mut` -> `mark_dirty`).
pub fn with_bridge_mut<R>(context: &Context, f: impl FnOnce(&mut RealmBridge) -> R) -> Option<R> {
    let mut host = context.realm().host_defined_mut();
    host.get_mut::<RealmBridge>().map(f)
}

/// Sets or clears `chrome.runtime.lastError` in the active realm.
pub fn set_last_error(context: &Context, message: Option<String>) {
    let _ = with_bridge_mut(context, |bridge| {
        bridge.last_error = message;
    });
}

/// Reads `chrome.runtime.lastError` in the active realm.
pub fn current_last_error(context: &Context) -> Option<String> {
    with_bridge(context, |bridge| bridge.last_error.clone()).flatten()
}

/// Builds a Chrome-style Event object (`addListener`, `removeListener`, `hasListener`,
/// `hasListeners`) stored in `RealmBridge::events` under `event_name`.
pub fn make_event(context: &mut Context, event_name: &'static str) -> JsResult<JsObject> {
    let ev = native::object(context);
    let add = closure(
        context,
        "addListener",
        1,
        event_add_listener,
        Capture(event_name),
    );
    let remove = closure(
        context,
        "removeListener",
        1,
        event_remove_listener,
        Capture(event_name),
    );
    let has = closure(
        context,
        "hasListener",
        1,
        event_has_listener,
        Capture(event_name),
    );
    let has_any = closure(
        context,
        "hasListeners",
        0,
        event_has_any,
        Capture(event_name),
    );
    ev.set(js_string!("addListener"), add, false, context)?;
    ev.set(js_string!("removeListener"), remove, false, context)?;
    ev.set(js_string!("hasListener"), has, false, context)?;
    ev.set(js_string!("hasListeners"), has_any, false, context)?;
    Ok(ev)
}

fn event_add_listener(
    _: &JsValue,
    args: &[JsValue],
    name: &Capture<&'static str>,
    cx: &mut Context,
) -> JsResult<JsValue> {
    let cb = arg(args, 0);
    let Some(func) = cb.as_object().filter(|o| o.is_callable()) else {
        return Err(type_error("Event listener must be a function."));
    };
    let _ = with_bridge_mut(cx, |bridge| {
        let list = bridge.events.entry(name.0.to_owned()).or_default();
        if !list
            .iter()
            .any(|existing| JsObject::equals(&existing.to_js_object(), &func))
        {
            list.push(HeapObj::from_js_object(func.clone()));
        }
    });
    Ok(JsValue::undefined())
}

fn event_remove_listener(
    _: &JsValue,
    args: &[JsValue],
    name: &Capture<&'static str>,
    cx: &mut Context,
) -> JsResult<JsValue> {
    if let Some(func) = arg(args, 0).as_object() {
        let _ = with_bridge_mut(cx, |bridge| {
            if let Some(list) = bridge.events.get_mut(name.0) {
                list.retain(|existing| !JsObject::equals(&existing.to_js_object(), &func));
            }
        });
    }
    Ok(JsValue::undefined())
}

fn event_has_listener(
    _: &JsValue,
    args: &[JsValue],
    name: &Capture<&'static str>,
    cx: &mut Context,
) -> JsResult<JsValue> {
    let found = arg(args, 0)
        .as_object()
        .and_then(|func| {
            with_bridge(cx, |bridge| {
                bridge.events.get(name.0).is_some_and(|list| {
                    list.iter()
                        .any(|existing| JsObject::equals(&existing.to_js_object(), &func))
                })
            })
        })
        .unwrap_or(false);
    Ok(JsValue::from(found))
}

fn event_has_any(
    _: &JsValue,
    _: &[JsValue],
    name: &Capture<&'static str>,
    cx: &mut Context,
) -> JsResult<JsValue> {
    let any = with_bridge(cx, |bridge| {
        bridge
            .events
            .get(name.0)
            .is_some_and(|list| !list.is_empty())
    })
    .unwrap_or(false);
    Ok(JsValue::from(any))
}

/// Returns a snapshot of listeners currently registered for `event_name` in the active realm.
pub fn event_listeners(context: &Context, event_name: &str) -> Vec<JsObject> {
    with_bridge(context, |bridge| {
        bridge
            .events
            .get(event_name)
            .map(|list| list.iter().map(HeapObj::to_js_object).collect())
            .unwrap_or_default()
    })
    .unwrap_or_default()
}

/// Dispatches an event to all registered listeners in the active realm.
pub fn dispatch_event(context: &mut Context, event_name: &str, args: &[JsValue]) -> Vec<JsValue> {
    let listeners = event_listeners(context, event_name);
    let mut results = Vec::with_capacity(listeners.len());
    for listener in listeners {
        if let Ok(val) = listener.call(&JsValue::undefined(), args, context) {
            results.push(val);
        }
    }
    let _ = context.run_jobs();
    results
}

type ReplySlot = Arc<Mutex<Option<mpsc::SyncSender<Result<Value, String>>>>>;

/// Dispatches `chrome.runtime.onMessage` with Chrome's `(message, sender, sendResponse)` protocol
/// and delivers the final response asynchronously via `tx`.
///
/// Supports synchronous `sendResponse(...)`, returning `true` for deferred `sendResponse(...)`
/// (e.g. after `fetch()` or `setTimeout`), and returning a `Promise` (MV3/WebExtension style).
pub fn dispatch_runtime_message_async(
    context: &mut Context,
    message: &ExtensionMessage,
    tx: mpsc::SyncSender<Result<Value, String>>,
) {
    let listeners = event_listeners(context, "runtime.onMessage");
    if listeners.is_empty() {
        let _ = tx.send(Err("No runtime.onMessage listener registered.".to_owned()));
        return;
    }
    let js_msg = match json_to_js(&message.payload, context) {
        Ok(v) => v,
        Err(e) => {
            let _ = tx.send(Err(e.to_string()));
            return;
        }
    };
    let sender_json = serde_json::to_value(&message.sender).unwrap_or(Value::Null);
    let js_sender = match json_to_js(&sender_json, context) {
        Ok(v) => v,
        Err(e) => {
            let _ = tx.send(Err(e.to_string()));
            return;
        }
    };

    let sender_slot: ReplySlot = Arc::new(Mutex::new(Some(tx)));
    let send_response = closure(
        context,
        "sendResponse",
        1,
        |_, args, slot: &Capture<ReplySlot>, cx| {
            let val = js_to_json(&arg(args, 0), cx)?;
            deliver_reply(&slot.0, Ok(val));
            Ok(JsValue::undefined())
        },
        Capture(Arc::clone(&sender_slot)),
    );

    let mut waiting_async = false;
    for listener in listeners {
        let ret = listener.call(
            &JsValue::undefined(),
            &[
                js_msg.clone(),
                js_sender.clone(),
                send_response.clone().into(),
            ],
            context,
        );
        if sender_slot
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_none()
        {
            return;
        }
        if let Ok(val) = ret {
            if val.as_boolean() == Some(true) {
                waiting_async = true;
                continue;
            }
            if let Some(obj) = val.as_object()
                && let Ok(promise) = JsPromise::from_object(obj)
            {
                if resolve_promise_reply(&promise, &sender_slot, context) {
                    return;
                }
                waiting_async = true;
            }
        }
    }
    if !waiting_async {
        // Unblock the sender BEFORE pumping microtasks queued by the listener (e.g. Dark Reader's
        // `TabManager.onMessage` queuing `.then(() => chrome.tabs.sendMessage(tabId, ...))`), so
        // cross-process message round-trips cannot deadlock against the waiting caller.
        deliver_reply(&sender_slot, Ok(Value::Null));
    }
    let _ = context.run_jobs();
}

fn deliver_reply(slot: &ReplySlot, res: Result<Value, String>) {
    if let Some(ch) = slot.lock().unwrap_or_else(|e| e.into_inner()).take() {
        let _ = ch.send(res);
    }
}

/// Resolves an already-settled listener `Promise` immediately (returning `true`), or hooks
/// `.then(onFulfilled, onRejected)` for a pending `Promise` (returning `false`).
fn resolve_promise_reply(promise: &JsPromise, slot: &ReplySlot, context: &mut Context) -> bool {
    match promise.state() {
        verve::boa_engine::builtins::promise::PromiseState::Fulfilled(v) => {
            deliver_reply(slot, js_to_json(&v, context).map_err(|e| e.to_string()));
            true
        }
        verve::boa_engine::builtins::promise::PromiseState::Rejected(err) => {
            let msg = text_of(&err, context).unwrap_or_else(|_| "Promise rejected".into());
            deliver_reply(slot, Err(msg));
            true
        }
        verve::boa_engine::builtins::promise::PromiseState::Pending => {
            let on_ok = closure(
                context,
                "onMessageFulfilled",
                1,
                |_, args, s: &Capture<ReplySlot>, cx| {
                    deliver_reply(
                        &s.0,
                        js_to_json(&arg(args, 0), cx).map_err(|e| e.to_string()),
                    );
                    Ok(JsValue::undefined())
                },
                Capture(Arc::clone(slot)),
            );
            let on_err = closure(
                context,
                "onMessageRejected",
                1,
                |_, args, s: &Capture<ReplySlot>, cx| {
                    let msg =
                        text_of(&arg(args, 0), cx).unwrap_or_else(|_| "Promise rejected".into());
                    deliver_reply(&s.0, Err(msg));
                    Ok(JsValue::undefined())
                },
                Capture(Arc::clone(slot)),
            );
            let _ = promise.then(
                Some(JsFunction::from_object_unchecked(on_ok)),
                Some(JsFunction::from_object_unchecked(on_err)),
                context,
            );
            false
        }
    }
}

/// Dispatches `chrome.runtime.onMessage` synchronously (used in content scripts where no
/// separate event-loop pump is active).
pub fn dispatch_runtime_message(
    context: &mut Context,
    message: &ExtensionMessage,
) -> Result<Value, String> {
    let (tx, rx) = mpsc::sync_channel(1);
    dispatch_runtime_message_async(context, message, tx);
    let _ = context.run_jobs();
    rx.try_recv().unwrap_or(Ok(Value::Null))
}

/// Builds a Chrome `Port` JS object (`name`, `sender`, `postMessage`, `disconnect`, `onMessage`,
/// `onDisconnect`) and registers it in `RealmBridge::ports`.
pub fn make_port_object(context: &mut Context, descriptor: &PortDescriptor) -> JsResult<JsObject> {
    let port_id = descriptor.port_id;
    let port = native::object(context);
    port.set(
        js_string!("name"),
        js_text(&descriptor.name),
        false,
        context,
    )?;
    let sender_val = serde_json::to_value(&descriptor.sender).unwrap_or(Value::Null);
    let js_sender = json_to_js(&sender_val, context)?;
    port.set(js_string!("sender"), js_sender, false, context)?;

    let msg_ev = make_port_event(context)?;
    let disc_ev = make_port_event(context)?;
    port.set(js_string!("onMessage"), msg_ev, false, context)?;
    port.set(js_string!("onDisconnect"), disc_ev, false, context)?;

    let post = closure(
        context,
        "postMessage",
        1,
        |_, args, pid: &Capture<u64>, cx| {
            let ext = current_ext(cx)?;
            let payload = js_to_json(&arg(args, 0), cx)?;
            let packet = PortPacket::Message {
                port_id: pid.0,
                payload,
            };
            ext.router
                .post_port_message(packet)
                .map_err(native::error)?;
            Ok(JsValue::undefined())
        },
        Capture(port_id),
    );
    let disconnect = closure(
        context,
        "disconnect",
        0,
        |_, _, pid: &Capture<u64>, cx| {
            let ext = current_ext(cx)?;
            let _ = with_bridge_mut(cx, |bridge| {
                bridge.ports.remove(&pid.0);
            });
            let _ = ext
                .router
                .post_port_message(PortPacket::Disconnect { port_id: pid.0 });
            Ok(JsValue::undefined())
        },
        Capture(port_id),
    );
    port.set(js_string!("postMessage"), post, false, context)?;
    port.set(js_string!("disconnect"), disconnect, false, context)?;

    let _ = with_bridge_mut(context, |bridge| {
        bridge
            .ports
            .insert(port_id, HeapObj::from_js_object(port.clone()));
    });
    Ok(port)
}

#[derive(Trace, JsData)]
struct PortEventListeners(Vec<HeapObj>);

fn make_port_event(context: &mut Context) -> JsResult<JsObject> {
    let proto = context.intrinsics().constructors().object().prototype();
    let ev =
        JsObject::from_proto_and_data_in(proto, PortEventListeners(Vec::new()), context.heap_mut());
    let add = function(context, "addListener", 1, |this, args, _| {
        let Some(obj) = this.as_object() else {
            return Err(type_error("Invalid port event target."));
        };
        let Some(mut data) = obj.downcast_mut::<PortEventListeners>() else {
            return Err(type_error("Invalid port event target."));
        };
        let Some(cb) = arg(args, 0).as_object().filter(|o| o.is_callable()) else {
            return Err(type_error("Listener must be a function."));
        };
        data.0.push(HeapObj::from_js_object(cb));
        Ok(JsValue::undefined())
    });
    let remove = function(context, "removeListener", 1, |this, args, _| {
        if let Some(obj) = this.as_object()
            && let Some(mut data) = obj.downcast_mut::<PortEventListeners>()
            && let Some(cb) = arg(args, 0).as_object()
        {
            data.0.retain(|x| !JsObject::equals(&x.to_js_object(), &cb));
        }
        Ok(JsValue::undefined())
    });
    let has = function(context, "hasListener", 1, |this, args, _| {
        let found = this
            .as_object()
            .and_then(|obj| {
                let data = obj.downcast_ref::<PortEventListeners>()?;
                let cb = arg(args, 0).as_object()?;
                Some(
                    data.0
                        .iter()
                        .any(|x| JsObject::equals(&x.to_js_object(), &cb)),
                )
            })
            .unwrap_or(false);
        Ok(JsValue::from(found))
    });
    ev.set(js_string!("addListener"), add, false, context)?;
    ev.set(js_string!("removeListener"), remove, false, context)?;
    ev.set(js_string!("hasListener"), has, false, context)?;
    Ok(ev)
}

/// Dispatches an incoming [`PortPacket`] to the active realm.
pub fn dispatch_port_packet(context: &mut Context, packet: &PortPacket) {
    match packet {
        PortPacket::Connect(desc) => {
            if let Ok(port) = make_port_object(context, desc) {
                dispatch_event(context, "runtime.onConnect", &[port.into()]);
            }
        }
        PortPacket::Message { port_id, payload } => {
            let port = with_bridge(context, |bridge| {
                bridge.ports.get(port_id).map(HeapObj::to_js_object)
            })
            .flatten();
            if let Some(port) = port
                && let Ok(js_payload) = json_to_js(payload, context)
            {
                fire_port_event(
                    context,
                    &port,
                    "onMessage",
                    &[js_payload, port.clone().into()],
                );
            }
        }
        PortPacket::Disconnect { port_id } => {
            let port = with_bridge_mut(context, |bridge| {
                bridge.ports.remove(port_id).map(|h| h.to_js_object())
            })
            .flatten();
            if let Some(port) = port {
                fire_port_event(context, &port, "onDisconnect", &[port.clone().into()]);
            }
        }
    }
}

fn fire_port_event(context: &mut Context, port: &JsObject, field: &str, args: &[JsValue]) {
    let Ok(ev_val) = port.get(JsString::from(field), context) else {
        return;
    };
    let Some(ev_obj) = ev_val.as_object() else {
        return;
    };
    let listeners: Vec<JsObject> = ev_obj
        .downcast_ref::<PortEventListeners>()
        .map(|d| d.0.iter().map(HeapObj::to_js_object).collect())
        .unwrap_or_default();
    for cb in listeners {
        let _ = cb.call(&JsValue::undefined(), args, context);
    }
    let _ = context.run_jobs();
}

/// Completes a Chrome API call with MV3 dual callback + Promise semantics:
/// - If `callback` is provided: invokes `callback(result)` (or `callback()` with
///   `chrome.runtime.lastError` set on error) and returns `undefined`.
/// - Otherwise: returns a resolved or rejected `Promise`.
pub fn finish_call(
    context: &mut Context,
    callback: Option<JsObject>,
    outcome: Result<JsValue, String>,
) -> JsResult<JsValue> {
    if let Some(cb) = callback {
        match outcome {
            Ok(val) => {
                set_last_error(context, None);
                let _ = cb.call(&JsValue::undefined(), &[val], context);
            }
            Err(msg) => {
                set_last_error(context, Some(msg));
                let _ = cb.call(&JsValue::undefined(), &[], context);
                set_last_error(context, None);
            }
        }
        return Ok(JsValue::undefined());
    }
    match outcome {
        Ok(val) => Ok(JsPromise::resolve(val, context)?.into()),
        Err(msg) => Ok(JsPromise::reject(native::error(&msg), context)?.into()),
    }
}

type AsyncOutcome = Result<Option<Value>, String>;

#[derive(Trace)]
struct AsyncCallState {
    #[boa_heap(ignore)]
    rx: Mutex<Option<mpsc::Receiver<AsyncOutcome>>>,
    #[boa_heap(ignore)]
    timer_id: Arc<AtomicU32>,
    cb: Option<HeapObj>,
    resolve: Option<HeapObj>,
    reject: Option<HeapObj>,
}

fn poll_async_call(
    _: &JsValue,
    _: &[JsValue],
    state: &AsyncCallState,
    cx: &mut Context,
) -> JsResult<JsValue> {
    let outcome = {
        let mut guard = state.rx.lock().unwrap_or_else(|e| e.into_inner());
        let Some(rx) = guard.as_ref() else {
            return Ok(JsValue::undefined());
        };
        match rx.try_recv() {
            Ok(res) => {
                *guard = None;
                res
            }
            Err(mpsc::TryRecvError::Empty) => return Ok(JsValue::undefined()),
            Err(mpsc::TryRecvError::Disconnected) => {
                *guard = None;
                Err("Extension IPC worker disconnected.".to_owned())
            }
        }
    };
    let tid = state.timer_id.swap(0, Ordering::AcqRel);
    if tid != 0 {
        verve::clear_timer(cx, tid);
    }
    settle_async_outcome(cx, state, outcome);
    Ok(JsValue::undefined())
}

fn settle_async_outcome(
    cx: &mut Context,
    state: &AsyncCallState,
    outcome: Result<Option<Value>, String>,
) {
    if let Some(cb) = &state.cb {
        let cb_obj = cb.to_js_object();
        match outcome {
            Ok(opt) => {
                let js = match opt {
                    Some(v) => json_to_js(&v, cx).unwrap_or_else(|_| JsValue::undefined()),
                    None => JsValue::undefined(),
                };
                set_last_error(cx, None);
                let _ = cb_obj.call(&JsValue::undefined(), &[js], cx);
            }
            Err(msg) => {
                set_last_error(cx, Some(msg));
                let _ = cb_obj.call(&JsValue::undefined(), &[], cx);
                set_last_error(cx, None);
            }
        }
        return;
    }
    match outcome {
        Ok(opt) => {
            if let Some(resolve) = &state.resolve {
                let js = match opt {
                    Some(v) => json_to_js(&v, cx).unwrap_or_else(|_| JsValue::undefined()),
                    None => JsValue::undefined(),
                };
                let _ = resolve
                    .to_js_object()
                    .call(&JsValue::undefined(), &[js], cx);
            }
        }
        Err(msg) => {
            if let Some(reject) = &state.reject {
                let err = native::error(&msg)
                    .into_opaque(cx)
                    .unwrap_or_else(|_| js_text(&msg));
                let _ = reject
                    .to_js_object()
                    .call(&JsValue::undefined(), &[err], cx);
            }
        }
    }
}

/// Executes a blocking cross-process Chrome API call off the JS isolate thread and settles its
/// returned `Promise` (or invokes `callback` with `chrome.runtime.lastError`) on the event loop,
/// preventing bidirectional `sendMessage <-> executeScript` deadlocks across processes.
pub fn finish_async_json_call(
    context: &mut Context,
    callback: Option<JsObject>,
    work: impl FnOnce() -> Result<Option<Value>, String> + Send + 'static,
) -> JsResult<JsValue> {
    let set_interval = context
        .global_object()
        .get(js_string!("setInterval"), context)
        .ok()
        .and_then(|v| v.as_object())
        .filter(|o| o.is_callable());
    let Some(set_interval) = set_interval else {
        let outcome = work().and_then(|opt| match opt {
            Some(v) => json_to_js(&v, context).map_err(|e| e.to_string()),
            None => Ok(JsValue::undefined()),
        });
        return finish_call(context, callback, outcome);
    };

    let (tx, rx) = mpsc::sync_channel(1);
    let waker = verve::realm_waker(context);
    let _ = std::thread::Builder::new()
        .name("verve-ext-async-ipc".to_owned())
        .spawn(move || {
            let _ = tx.send(work());
            waker();
        });

    let timer_id = Arc::new(AtomicU32::new(0));
    let (ret_val, cb_obj, resolve_obj, reject_obj) = if let Some(cb) = callback {
        (
            JsValue::undefined(),
            Some(HeapObj::from_js_object(cb)),
            None,
            None,
        )
    } else {
        let (promise, resolvers) = JsPromise::new_pending(context);
        (
            JsValue::from(promise),
            None,
            Some(HeapObj::from_js_object(resolvers.resolve.into())),
            Some(HeapObj::from_js_object(resolvers.reject.into())),
        )
    };

    let state = AsyncCallState {
        rx: Mutex::new(Some(rx)),
        timer_id: Arc::clone(&timer_id),
        cb: cb_obj,
        resolve: resolve_obj,
        reject: reject_obj,
    };
    let poll_fn = closure(context, "__extAsyncPoll", 0, poll_async_call, state);
    if let Ok(id_val) = set_interval.call(
        &JsValue::undefined(),
        &[poll_fn.into(), JsValue::from(4)],
        context,
    ) && let Some(num) = id_val.as_number()
    {
        timer_id.store(num as u32, Ordering::Release);
    }
    Ok(ret_val)
}

/// Extracts an optional trailing callback function from `args`.
pub fn take_callback(args: &[JsValue]) -> (&[JsValue], Option<JsObject>) {
    if let Some(last) = args.last()
        && let Some(obj) = last.as_object()
        && obj.is_callable()
    {
        return (&args[..args.len() - 1], Some(obj));
    }
    (args, None)
}

/// Defines a read-only getter property on `target`.
pub fn define_getter(
    context: &mut Context,
    target: &JsObject,
    name: &str,
    getter: verve::boa_engine::native_function::NativeFunctionPointer,
) -> JsResult<()> {
    let f = function(context, name, 0, getter);
    target.define_property_or_throw(
        JsString::from(name),
        PropertyDescriptor::builder()
            .get(f)
            .enumerable(true)
            .configurable(true),
        context,
    )?;
    Ok(())
}

/// Converts a [`serde_json::Value`] into a Boa [`JsValue`] in the active realm.
pub fn json_to_js(value: &Value, context: &mut Context) -> JsResult<JsValue> {
    match value {
        Value::Null => Ok(JsValue::null()),
        Value::Bool(b) => Ok(JsValue::from(*b)),
        Value::Number(n) => {
            if let Some(i) = n.as_i64()
                && let Ok(i32_val) = i32::try_from(i)
            {
                return Ok(JsValue::from(i32_val));
            }
            Ok(JsValue::from(n.as_f64().unwrap_or(0.0)))
        }
        Value::String(s) => Ok(js_text(s)),
        Value::Array(items) => {
            let arr = JsArray::new(context)?;
            for item in items {
                let js_item = json_to_js(item, context)?;
                arr.push(js_item, context)?;
            }
            Ok(arr.into())
        }
        Value::Object(map) => {
            let obj = native::object(context);
            for (k, v) in map {
                let js_v = json_to_js(v, context)?;
                obj.set(JsString::from(k.as_str()), js_v, false, context)?;
            }
            Ok(obj.into())
        }
    }
}

/// Converts a Boa [`JsValue`] into a [`serde_json::Value`] (matching Chrome's JSON-serializable
/// message/storage rules).
pub fn js_to_json(value: &JsValue, context: &mut Context) -> JsResult<Value> {
    if value.is_undefined() || value.is_null() {
        return Ok(Value::Null);
    }
    if let Some(b) = value.as_boolean() {
        return Ok(Value::Bool(b));
    }
    if let Some(n) = value.as_number() {
        if n.is_finite() {
            if n.fract() == 0.0 && n >= i64::MIN as f64 && n <= i64::MAX as f64 {
                return Ok(Value::from(n as i64));
            }
            return Ok(serde_json::Number::from_f64(n)
                .map(Value::Number)
                .unwrap_or(Value::Null));
        }
        return Ok(Value::Null);
    }
    if let Some(s) = value.as_string() {
        return Ok(Value::String(s.to_std_string_lossy()));
    }
    if let Some(obj) = value.as_object() {
        if obj.is_array() {
            let items = native::list_of(value, context)?;
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                out.push(js_to_json(&item, context)?);
            }
            return Ok(Value::Array(out));
        }
        let keys = obj.own_property_keys(context)?;
        let mut map = serde_json::Map::new();
        for key in keys {
            let name = match &key {
                PropertyKey::String(s) => s.to_std_string_lossy(),
                PropertyKey::Index(i) => i.get().to_string(),
                PropertyKey::Symbol(_) => continue,
            };
            let v = obj.get(key, context)?;
            if v.is_undefined() || v.as_object().is_some_and(|o| o.is_callable()) {
                continue;
            }
            map.insert(name, js_to_json(&v, context)?);
        }
        return Ok(Value::Object(map));
    }
    Ok(Value::Null)
}
