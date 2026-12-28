//! `node:worker_threads`: real multi-threaded Node workers backed by dedicated Verve isolates.
//!
//! Each `new Worker(filenameOrCode, options)` spawns an OS thread with its own Boa realm and
//! event loop, inheriting permissions (including native `.node` addons), `cwd`, `--expose-gc`,
//! and a clone of `environmentData`. Messages and `workerData` cross via [`Cloned::from_value_shared`],
//! allowing `SharedArrayBuffer` and typed-array views over it to share backing memory across threads.

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use boa_engine::object::builtins::JsPromise;
use boa_engine::{
    Context, JsError, JsObject, JsResult, JsString, JsValue, Source, js_string,
    property::PropertyDescriptor,
};

use crate::clone::Cloned;
use crate::native::{
    ClassSpec, arg, arg_text, class, coded_error, exports, get, invoke, js_text, object, text_of,
};
use crate::{Permissions, Runtime, WakeSlot, shared};

const WORKER_STACK: usize = 16 * 1024 * 1024;
static NEXT_THREAD_ID: AtomicU32 = AtomicU32::new(1);

/// Lightweight condvar wakeup signal for a worker thread's event loop.
#[derive(Default)]
struct Signal {
    ready: Mutex<bool>,
    changed: Condvar,
}

impl Signal {
    fn raise(&self) {
        let Ok(mut ready) = self.ready.lock() else {
            return;
        };
        *ready = true;
        self.changed.notify_one();
    }

    fn wait(&self, max: Option<Duration>) {
        let Ok(mut ready) = self.ready.lock() else {
            return;
        };
        if !*ready {
            match max {
                Some(limit) if !limit.is_zero() => {
                    let _ = self.changed.wait_timeout(ready, limit);
                    return;
                }
                Some(_) => return,
                None => {
                    if let Ok(g) = self.changed.wait(ready) {
                        ready = g;
                    } else {
                        return;
                    }
                }
            }
        }
        *ready = false;
    }
}

/// Messages sent from the parent thread to a `worker_threads.Worker`.
enum ToWorker {
    Message(Cloned),
    Terminate,
}

/// Lifecycle and data events sent from a `worker_threads.Worker` back to its parent thread.
enum FromWorker {
    Online,
    Message(Cloned),
    Error {
        name: String,
        message: String,
        stack: Option<String>,
        code: Option<String>,
    },
    Exit(i32),
}

/// Shared cross-thread handle for aborting a worker immediately.
struct WorkerControl {
    interrupt: Mutex<Option<crate::isolate::InterruptHandle>>,
    terminated: AtomicBool,
    signal: Arc<Signal>,
}

impl WorkerControl {
    fn new(signal: Arc<Signal>) -> Self {
        Self {
            interrupt: Mutex::new(None),
            terminated: AtomicBool::new(false),
            signal,
        }
    }

    fn set_interrupt(&self, handle: crate::isolate::InterruptHandle) {
        if let Ok(mut guard) = self.interrupt.lock() {
            if self.terminated.load(Ordering::Acquire) {
                handle.interrupt();
            }
            *guard = Some(handle);
        }
    }

    fn request_terminate(&self) {
        self.terminated.store(true, Ordering::Release);
        if let Ok(guard) = self.interrupt.lock()
            && let Some(handle) = guard.as_ref()
        {
            handle.interrupt();
        }
        self.signal.raise();
    }
}

/// Parent-side record for one live `worker_threads.Worker`.
pub(crate) struct NodeWorkerSlot {
    id: u32,
    object: JsObject,
    to: Sender<ToWorker>,
    from: Receiver<FromWorker>,
    heard: VecDeque<FromWorker>,
    control: Arc<WorkerControl>,
    refed: bool,
    exited: Option<i32>,
    terminate_resolvers: Vec<boa_engine::object::builtins::JsFunction>,
}

/// Per-worker state stored in `Shared::node_worker_self` inside a worker thread's own realm.
pub(crate) struct NodeWorkerSelf {
    thread_id: u32,
    worker_data: Cloned,
    to_parent: Sender<FromWorker>,
    parent_wake: Arc<WakeSlot>,
    parent_port: RefCell<Option<JsObject>>,
    port_closed: Cell<bool>,
    port_refed: Cell<bool>,
    exiting_requested: AtomicBool,
    exit_code: AtomicI32,
}

impl NodeWorkerSelf {
    fn send_parent(&self, event: FromWorker) {
        let _ = self.to_parent.send(event);
        self.parent_wake.wake();
    }
}

/// Per-realm `setEnvironmentData` store.
struct EnvironmentData(JsObject);

fn environment_data(context: &mut Context) -> JsResult<JsObject> {
    if let Some(data) = context.get_data::<EnvironmentData>() {
        return Ok(data.0.clone());
    }
    let map = crate::native::construct_global(context, "Map", &[])?;
    context.insert_data(EnvironmentData(map.clone()));
    Ok(map)
}

/// Called by `process.exit(code)` when running inside a `worker_threads.Worker`.
///
/// Records the requested exit code, interrupts the VM immediately, and returns an uncatchable
/// `RuntimeLimitError::Interrupted` so any C N-API `napi_call_function` sees `napi_pending_exception`
/// while deferring `addon::shutdown` until the worker's JS stack has unwound.
pub(crate) fn request_exit(context: &mut Context, code: Option<i32>) -> Option<JsError> {
    let worker = shared(context).node_worker_self.borrow().clone()?;
    let resolved = code.unwrap_or_else(|| crate::process::exit_code(context));
    worker.exit_code.store(resolved, Ordering::Release);
    worker.exiting_requested.store(true, Ordering::Release);
    context.interrupt_handle().interrupt();
    Some(boa_engine::RuntimeLimitError::Interrupted.into())
}

/// Launch configuration sent across to the new worker OS thread.
struct Launch {
    thread_id: u32,
    entry: Entry,
    worker_data: Cloned,
    env_data: Option<Cloned>,
    cwd: String,
    permissions: Permissions,
    worker_permissions: Permissions,
    expose_gc: bool,
    is_cli_process: bool,
    argv: Vec<String>,
    argv0: String,
    exec_path: String,
    exec_argv: Vec<String>,
    env: Vec<(String, String)>,
    electron: bool,
    no_warnings: bool,
    proxy: Option<crate::network::proxy::Source>,
    trusted: Vec<Vec<u8>>,
    code_cache_protection: crate::code_cache::Protection,
    parent_wake: Arc<WakeSlot>,
    control: Arc<WorkerControl>,
    signal: Arc<Signal>,
}

enum Entry {
    Eval(String),
    File(PathBuf),
}

/// Builds the `node:worker_threads` module object for the current realm (main thread or worker).
pub(crate) fn module(context: &mut Context, _: &str) -> JsResult<JsValue> {
    let module = object(context);
    let self_state = shared(context).node_worker_self.borrow().clone();
    match self_state {
        Some(ref ws) => {
            module.set(js_string!("isMainThread"), false, false, context)?;
            module.set(js_string!("threadId"), ws.thread_id, false, context)?;
            let data = ws.worker_data.to_value(context)?;
            module.set(js_string!("workerData"), data, false, context)?;
            let port = get_or_create_parent_port(ws, context)?;
            module.set(js_string!("parentPort"), port, false, context)?;
        }
        None => {
            module.set(js_string!("isMainThread"), true, false, context)?;
            module.set(js_string!("parentPort"), JsValue::null(), false, context)?;
            module.set(js_string!("workerData"), JsValue::null(), false, context)?;
            module.set(js_string!("threadId"), 0, false, context)?;
        }
    }
    module.set(js_string!("isInternalThread"), false, false, context)?;
    let limits = object(context);
    module.set(js_string!("resourceLimits"), limits, false, context)?;
    let share = boa_engine::JsSymbol::new(Some(js_string!("nodejs.worker_threads.SHARE_ENV")))
        .map_or(JsValue::undefined(), JsValue::from);
    module.set(js_string!("SHARE_ENV"), share, false, context)?;
    for name in ["MessageChannel", "MessagePort", "BroadcastChannel"] {
        let global = crate::native::global(context, name)?;
        module.set(JsString::from(name), global, false, context)?;
    }
    let emitter = crate::modules::node_module(context, "events")?.as_object();
    let (worker, _) = class(
        context,
        ClassSpec {
            name: "Worker",
            length: 2,
            parent: emitter.as_ref(),
            init: worker_init,
            methods: &[
                ("postMessage", 2, worker_post_message),
                ("terminate", 0, worker_terminate),
                ("ref", 0, worker_ref),
                ("unref", 0, worker_unref),
                ("getHeapSnapshot", 0, |_, _, cx| {
                    let err =
                        coded_error(cx, "The worker is not running", "ERR_WORKER_NOT_RUNNING");
                    let err_val = err.into_opaque(cx)?;
                    Ok(JsPromise::reject(JsError::from_opaque(err_val), cx)?.into())
                }),
            ],
            ..ClassSpec::default()
        },
    )?;
    module.set(js_string!("Worker"), worker, false, context)?;
    exports(
        context,
        &module,
        &[
            (
                "markAsUntransferable",
                1,
                |_, _, _| Ok(JsValue::undefined()),
            ),
            ("isMarkedAsUntransferable", 1, |_, _, _| Ok(false.into())),
            ("markAsUncloneable", 1, |_, _, _| Ok(JsValue::undefined())),
            ("moveMessagePortToContext", 2, |_, args, _| Ok(arg(args, 0))),
            (
                "receiveMessageOnPort",
                1,
                |_, _, _| Ok(JsValue::undefined()),
            ),
            ("getEnvironmentData", 1, |_, args, cx| {
                let map = environment_data(cx)?;
                invoke(&map.into(), "get", &[arg(args, 0)], cx)
            }),
            ("setEnvironmentData", 2, |_, args, cx| {
                let map: JsValue = environment_data(cx)?.into();
                if arg(args, 1).is_undefined() {
                    invoke(&map, "delete", &[arg(args, 0)], cx)?;
                } else {
                    invoke(&map, "set", &[arg(args, 0), arg(args, 1)], cx)?;
                }
                Ok(JsValue::undefined())
            }),
        ],
    )?;
    Ok(module.into())
}

fn get_or_create_parent_port(ws: &Rc<NodeWorkerSelf>, context: &mut Context) -> JsResult<JsObject> {
    if let Some(port) = ws.parent_port.borrow().clone() {
        return Ok(port);
    }
    let emitter = crate::modules::node_module(context, "events")?;
    let port = object(context);
    if let Some(emitter_obj) = emitter.as_object() {
        let proto = emitter_obj.get(js_string!("prototype"), context)?;
        port.set_prototype_in(proto.as_object(), context.heap_mut());
    }
    crate::call(context, &emitter, &port.clone().into(), &[])?;
    exports(
        context,
        &port,
        &[
            ("postMessage", 2, |_, args, cx| {
                check_transfer_list(&arg(args, 1), cx)?;
                let cloned = Cloned::from_value_shared(&arg(args, 0), cx)?;
                if let Some(ws) = shared(cx).node_worker_self.borrow().clone()
                    && !ws.port_closed.get()
                {
                    ws.send_parent(FromWorker::Message(cloned));
                }
                Ok(JsValue::undefined())
            }),
            ("close", 0, |this, _, cx| {
                if let Some(ws) = shared(cx).node_worker_self.borrow().clone()
                    && !ws.port_closed.replace(true)
                {
                    let _ = invoke(this, "emit", &[js_text("close")], cx);
                }
                Ok(JsValue::undefined())
            }),
            ("start", 0, |_, _, _| Ok(JsValue::undefined())),
            ("ref", 0, |this, _, cx| {
                if let Some(ws) = shared(cx).node_worker_self.borrow().clone() {
                    ws.port_refed.set(true);
                }
                Ok(this.clone())
            }),
            ("unref", 0, |this, _, cx| {
                if let Some(ws) = shared(cx).node_worker_self.borrow().clone() {
                    ws.port_refed.set(false);
                }
                Ok(this.clone())
            }),
        ],
    )?;
    *ws.parent_port.borrow_mut() = Some(port.clone());
    Ok(port)
}

/// Validates a `transferList` argument: refuses non-transferable external ArrayBuffers
/// (such as Node-API external buffers) with a `DataCloneError`, matching Node's behavior.
fn check_transfer_list(list: &JsValue, context: &mut Context) -> JsResult<()> {
    if list.is_undefined() || list.is_null() {
        return Ok(());
    }
    let items = crate::clone::entries(list, context)?;
    for item in items {
        let Some(obj) = item.as_object() else {
            continue;
        };
        if let Ok(ab) = boa_engine::object::builtins::JsArrayBuffer::from_object(obj.clone()) {
            if ab.is_external() {
                return Err(crate::dom_events::dom_exception_error(
                    context,
                    "ArrayBuffer is not detachable",
                    "DataCloneError",
                ));
            }
            let _ = ab.detach(&JsValue::undefined());
        } else if let Ok(ta) = boa_engine::object::builtins::JsTypedArray::from_object(obj) {
            let buf = ta.buffer(context)?;
            if let Some(buf_obj) = buf.as_object()
                && let Ok(ab) = boa_engine::object::builtins::JsArrayBuffer::from_object(buf_obj)
                && ab.is_external()
            {
                return Err(crate::dom_events::dom_exception_error(
                    context,
                    "ArrayBuffer is not detachable",
                    "DataCloneError",
                ));
            }
        }
    }
    Ok(())
}

fn worker_init(this: &JsObject, args: &[JsValue], context: &mut Context) -> JsResult<()> {
    crate::permission::worker(context)?;
    let emitter = crate::modules::node_module(context, "events")?;
    crate::call(context, &emitter, &this.clone().into(), &[])?;

    let options = arg(args, 1);
    let eval = if options.is_object() {
        get(&options, "eval", context)?.to_boolean()
    } else {
        false
    };
    let entry = if eval {
        Entry::Eval(arg_text(args, 0, context)?)
    } else {
        let raw = arg(args, 0);
        let path_str = if raw.is_object() && get(&raw, "href", context).is_ok_and(|h| h.is_string())
        {
            let href = text_of(&get(&raw, "href", context)?, context)?;
            if let Ok(url) = url::Url::parse(&href)
                && url.scheme() == "file"
            {
                crate::esm_resolve::file_path(&url)
                    .map(|p| p.to_string_lossy().into_owned())
                    .unwrap_or(href)
            } else {
                href
            }
        } else {
            arg_text(args, 0, context)?
        };
        let path = PathBuf::from(&path_str);
        let abs = if path.is_absolute() {
            crate::modules::clean(&path)
        } else {
            let cwd = PathBuf::from(shared(context).cwd.borrow().clone());
            crate::modules::clean(&cwd.join(path))
        };
        Entry::File(abs)
    };

    if options.is_object() {
        let transfer = get(&options, "transferList", context)?;
        check_transfer_list(&transfer, context)?;
    }

    let worker_data = if options.is_object() {
        let val = get(&options, "workerData", context)?;
        Cloned::from_value_shared(&val, context)?
    } else {
        Cloned::undefined()
    };

    let env_data = context
        .get_data::<EnvironmentData>()
        .map(|d| d.0.clone())
        .and_then(|map| Cloned::from_value_shared(&map.into(), context).ok());

    let thread_id = NEXT_THREAD_ID.fetch_add(1, Ordering::Relaxed);
    this.set(js_string!("threadId"), thread_id, false, context)?;
    this.define_property_or_throw(
        js_string!("__node_worker_id"),
        PropertyDescriptor::builder()
            .value(thread_id)
            .writable(false)
            .enumerable(false)
            .configurable(false),
        context,
    )?;

    let (to_tx, to_rx) = mpsc::channel();
    let (from_tx, from_rx) = mpsc::channel();
    let signal = Arc::new(Signal::default());
    let control = Arc::new(WorkerControl::new(Arc::clone(&signal)));

    let launch = build_launch(
        context,
        thread_id,
        entry,
        worker_data,
        env_data,
        &options,
        Arc::clone(&control),
        Arc::clone(&signal),
    )?;

    shared(context)
        .node_workers
        .borrow_mut()
        .push(NodeWorkerSlot {
            id: thread_id,
            object: this.clone(),
            to: to_tx,
            from: from_rx,
            heard: VecDeque::new(),
            control,
            refed: true,
            exited: None,
            terminate_resolvers: Vec::new(),
        });

    let spawned = std::thread::Builder::new()
        .name(format!("node-worker-{thread_id}"))
        .stack_size(WORKER_STACK)
        .spawn(move || {
            crate::set_thread_stack(WORKER_STACK);
            run_worker_thread(launch, to_rx, from_tx);
        });
    if let Err(err) = spawned {
        return Err(coded_error(
            context,
            &format!("Failed to start worker thread: {err}"),
            "ERR_WORKER_INIT_FAILED",
        ));
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn build_launch(
    context: &mut Context,
    thread_id: u32,
    entry: Entry,
    worker_data: Cloned,
    env_data: Option<Cloned>,
    options: &JsValue,
    control: Arc<WorkerControl>,
    signal: Arc<Signal>,
) -> JsResult<Launch> {
    let state = shared(context);
    let cwd = state.cwd.borrow().clone();
    let expose_gc = state.expose_gc.get();
    let is_cli_process = state.profile.borrow().is_some();
    let proc_info = state.process.borrow().clone();
    let net = state.network.borrow();
    let permissions = net.permissions.clone();
    let worker_permissions = net.worker_permissions.clone();
    let proxy = net.proxy.clone();
    let trusted = net.trusted.clone();
    let code_cache_protection = state.code_cache_protection.borrow().clone();
    let parent_wake = Arc::clone(&state.wake);
    let no_warnings = state
        .profile
        .borrow()
        .as_ref()
        .is_some_and(|p| p.no_warnings);
    drop(net);

    let mut argv = vec![proc_info.exec_path.clone()];
    match &entry {
        Entry::Eval(_) => argv.push("[worker eval]".to_owned()),
        Entry::File(path) => argv.push(path.to_string_lossy().into_owned()),
    }
    if options.is_object() {
        let extra = get(options, "argv", context)?;
        if extra.is_object() {
            for item in crate::native::list_of(&extra, context)? {
                argv.push(crate::print(&item));
            }
        }
    }

    let env: Vec<(String, String)> = std::env::vars_os()
        .map(|(k, v)| {
            (
                k.to_string_lossy().into_owned(),
                v.to_string_lossy().into_owned(),
            )
        })
        .collect();

    Ok(Launch {
        thread_id,
        entry,
        worker_data,
        env_data,
        cwd,
        permissions,
        worker_permissions,
        expose_gc,
        is_cli_process,
        argv,
        argv0: proc_info.argv0,
        exec_path: proc_info.exec_path,
        exec_argv: proc_info.exec_argv,
        env,
        electron: proc_info.electron_fields,
        no_warnings,
        proxy,
        trusted,
        code_cache_protection,
        parent_wake,
        control,
        signal,
    })
}

fn slot_id(this: &JsValue, context: &mut Context) -> JsResult<Option<u32>> {
    let Some(obj) = this.as_object() else {
        return Ok(None);
    };
    let val = obj.get(js_string!("__node_worker_id"), context)?;
    Ok(val.as_number().map(|n| n as u32))
}

fn worker_post_message(this: &JsValue, args: &[JsValue], cx: &mut Context) -> JsResult<JsValue> {
    check_transfer_list(&arg(args, 1), cx)?;
    let cloned = Cloned::from_value_shared(&arg(args, 0), cx)?;
    if let Some(id) = slot_id(this, cx)? {
        let state = shared(cx);
        let workers = state.node_workers.borrow();
        if let Some(slot) = workers.iter().find(|w| w.id == id && w.exited.is_none()) {
            let _ = slot.to.send(ToWorker::Message(cloned));
            slot.control.signal.raise();
        }
    }
    Ok(JsValue::undefined())
}

fn worker_terminate(this: &JsValue, _: &[JsValue], cx: &mut Context) -> JsResult<JsValue> {
    let (promise, resolvers) = JsPromise::new_pending(cx);
    if let Some(id) = slot_id(this, cx)? {
        let already = {
            let state = shared(cx);
            let mut workers = state.node_workers.borrow_mut();
            if let Some(slot) = workers.iter_mut().find(|w| w.id == id) {
                if let Some(code) = slot.exited {
                    Some(code)
                } else {
                    slot.terminate_resolvers.push(resolvers.resolve.clone());
                    let _ = slot.to.send(ToWorker::Terminate);
                    slot.control.request_terminate();
                    None
                }
            } else {
                Some(0)
            }
        };
        if let Some(code) = already {
            let _ = resolvers
                .resolve
                .call(&JsValue::undefined(), &[code.into()], cx);
        }
    } else {
        let _ = resolvers
            .resolve
            .call(&JsValue::undefined(), &[0.into()], cx);
    }
    Ok(promise.into())
}

fn worker_ref(this: &JsValue, _: &[JsValue], cx: &mut Context) -> JsResult<JsValue> {
    if let Some(id) = slot_id(this, cx)? {
        let state = shared(cx);
        if let Some(slot) = state
            .node_workers
            .borrow_mut()
            .iter_mut()
            .find(|w| w.id == id)
        {
            slot.refed = true;
        }
    }
    Ok(this.clone())
}

fn worker_unref(this: &JsValue, _: &[JsValue], cx: &mut Context) -> JsResult<JsValue> {
    if let Some(id) = slot_id(this, cx)? {
        let state = shared(cx);
        if let Some(slot) = state
            .node_workers
            .borrow_mut()
            .iter_mut()
            .find(|w| w.id == id)
        {
            slot.refed = false;
        }
    }
    Ok(this.clone())
}

// ─── Worker OS thread ───────────────────────────────────────────────────────────────────────

fn run_worker_thread(launch: Launch, inbox: Receiver<ToWorker>, out: Sender<FromWorker>) {
    let parent_wake = Arc::clone(&launch.parent_wake);
    let signal = Arc::clone(&launch.signal);
    let control = Arc::clone(&launch.control);
    let send_parent = |event: FromWorker| {
        let _ = out.send(event);
        parent_wake.wake();
    };

    let mut runtime = Runtime::new();
    let waker: crate::Waker = {
        let signal = Arc::clone(&signal);
        Arc::new(move || signal.raise())
    };
    runtime.set_waker(Some(Arc::clone(&waker)));
    runtime.set_permissions(launch.permissions.clone());
    runtime.set_worker_permissions(launch.worker_permissions);
    for pem in &launch.trusted {
        let _ = runtime.add_trusted_certificates(pem);
    }
    crate::network::set_realm_proxy(runtime.context(), launch.proxy);
    *shared(runtime.context()).cwd.borrow_mut() = launch.cwd.clone();
    shared(runtime.context())
        .code_cache_protection
        .borrow_mut()
        .inherit(launch.code_cache_protection);

    if launch.is_cli_process {
        let setup = crate::process::Setup {
            argv: launch.argv,
            argv0: launch.argv0,
            exec_path: launch.exec_path,
            exec_argv: launch.exec_argv,
            env: Some(launch.env),
            no_warnings: launch.no_warnings,
            electron: launch.electron,
            waker,
        };
        if let Err(err) = crate::process::become_process(runtime.context(), setup) {
            let msg = crate::describe(runtime.context(), &err);
            send_parent(FromWorker::Error {
                name: "Error".to_owned(),
                message: msg,
                stack: None,
                code: Some("ERR_WORKER_INIT_FAILED".to_owned()),
            });
            send_parent(FromWorker::Exit(1));
            return;
        }
    }

    if launch.expose_gc {
        let _ = crate::cli::install_expose_gc(runtime.context());
    }

    if let Some(env_data) = launch.env_data
        && let Ok(val) = env_data.to_value(runtime.context())
        && let Some(map) = val.as_object()
    {
        runtime.context().insert_data(EnvironmentData(map));
    }

    let self_state = Rc::new(NodeWorkerSelf {
        thread_id: launch.thread_id,
        worker_data: launch.worker_data,
        to_parent: out.clone(),
        parent_wake: Arc::clone(&parent_wake),
        parent_port: RefCell::new(None),
        port_closed: Cell::new(false),
        port_refed: Cell::new(true),
        exiting_requested: AtomicBool::new(false),
        exit_code: AtomicI32::new(0),
    });
    *shared(runtime.context()).node_worker_self.borrow_mut() = Some(Rc::clone(&self_state));
    control.set_interrupt(runtime.interrupt_handle());

    send_parent(FromWorker::Online);

    let mut uncaught_exit: Option<i32> = None;
    let started = match &launch.entry {
        Entry::Eval(code) => eval_worker_script(runtime.context(), code, &launch.cwd),
        Entry::File(path) => run_worker_file(runtime.context(), path),
    };
    if let Err(error) = started
        && !self_state.exiting_requested.load(Ordering::Acquire)
        && !control.terminated.load(Ordering::Acquire)
        && !crate::process::heard_by_listeners(runtime.context(), &error)
    {
        emit_worker_error(runtime.context(), &error, &send_parent);
        uncaught_exit = Some(1);
    }

    if !self_state.exiting_requested.load(Ordering::Acquire)
        && !control.terminated.load(Ordering::Acquire)
        && uncaught_exit.is_none()
    {
        runtime.run_microtasks();
        worker_event_loop(&mut runtime, &self_state, &inbox, &signal, &control);
    }

    runtime.interrupt_handle().clear();
    let code = if control.terminated.load(Ordering::Acquire) {
        1
    } else if self_state.exiting_requested.load(Ordering::Acquire) {
        self_state.exit_code.load(Ordering::Acquire)
    } else if let Some(err_code) = uncaught_exit {
        err_code
    } else {
        crate::process::exit_code(runtime.context())
    };
    let final_code = crate::process::exiting(runtime.context(), Some(code));
    {
        use std::io::Write;
        let _ = std::io::stdout().flush();
        let _ = std::io::stderr().flush();
    }
    send_parent(FromWorker::Exit(final_code));
}

fn eval_worker_script(context: &mut Context, code: &str, cwd: &str) -> JsResult<()> {
    let cwd_path = PathBuf::from(cwd);
    let module = object(context);
    let exports_obj = object(context);
    module.set(js_string!("exports"), exports_obj.clone(), false, context)?;
    module.set(js_string!("id"), js_text("[worker eval]"), false, context)?;
    module.set(
        js_string!("filename"),
        js_text("[worker eval]"),
        false,
        context,
    )?;
    module.set(js_string!("loaded"), false, false, context)?;
    let require = crate::modules::require_function(context, &cwd_path, Some(module.clone()))?;
    let global = context.global_object();
    for (name, value) in [
        ("module", JsValue::from(module)),
        ("exports", exports_obj.into()),
        ("require", require),
        ("__filename", js_text("[worker eval]")),
        ("__dirname", js_text(cwd)),
    ] {
        global.set(js_string!(name), value, false, context)?;
    }
    context.eval(Source::from_bytes(code).with_path(Path::new("[worker eval]")))?;
    Ok(())
}

fn run_worker_file(context: &mut Context, entry: &Path) -> JsResult<()> {
    crate::permission::read(context, entry)?;
    let source = std::fs::read_to_string(entry).map_err(|err| {
        coded_error(
            context,
            &format!("Cannot find module '{}': {err}", entry.display()),
            "MODULE_NOT_FOUND",
        )
    })?;
    let source = crate::modules::preprocess_source(entry, &source, context)?;
    match crate::modules::format(entry, &source, context)? {
        crate::modules::Format::Module => {
            let loader = shared(context).esm.clone();
            let url = loader.insert_source(entry, &source, context)?;
            let _ = loader.start(&url, context)?;
        }
        crate::modules::Format::CommonJs(script) => {
            crate::process::set_main(context, entry.to_path_buf());
            crate::modules::run_module_with(context, entry, &source, None, script)?;
        }
    }
    Ok(())
}

fn emit_worker_error(context: &mut Context, error: &JsError, send_parent: &impl Fn(FromWorker)) {
    let val = error.clone().into_opaque(context).unwrap_or_default();
    let (name, message, stack, code) = if let Some(obj) = val.as_object() {
        let name = obj
            .get(js_string!("name"), context)
            .ok()
            .filter(|v| !v.is_undefined())
            .map_or_else(|| "Error".to_owned(), |v| crate::print(&v));
        let message = obj
            .get(js_string!("message"), context)
            .ok()
            .filter(|v| !v.is_undefined())
            .map_or_else(|| crate::describe(context, error), |v| crate::print(&v));
        let stack = obj
            .get(js_string!("stack"), context)
            .ok()
            .and_then(|v| v.as_string().map(|s| s.to_std_string_escaped()));
        let code = obj
            .get(js_string!("code"), context)
            .ok()
            .and_then(|v| v.as_string().map(|s| s.to_std_string_escaped()));
        (name, message, stack, code)
    } else {
        (
            "Error".to_owned(),
            crate::describe(context, error),
            None,
            None,
        )
    };
    send_parent(FromWorker::Error {
        name,
        message,
        stack,
        code,
    });
}

fn parent_port_keeps_alive(ws: &NodeWorkerSelf, context: &mut Context) -> bool {
    if ws.port_closed.get() || !ws.port_refed.get() {
        return false;
    }
    let Some(port) = ws.parent_port.borrow().clone() else {
        return false;
    };
    invoke(
        &port.into(),
        "listenerCount",
        &[js_text("message")],
        context,
    )
    .ok()
    .and_then(|v| v.as_number())
    .is_some_and(|n| n > 0.0)
}

fn worker_alive(runtime: &mut Runtime, ws: &NodeWorkerSelf) -> bool {
    let context = runtime.context();
    #[cfg(feature = "web-worker")]
    if crate::worker::alive(context) {
        return true;
    }
    crate::has_ref_timers(context)
        || parent_port_keeps_alive(ws, context)
        || alive(context)
        || crate::network::keeps_alive(context)
        || crate::addon::has_active(context)
}

fn worker_event_loop(
    runtime: &mut Runtime,
    ws: &NodeWorkerSelf,
    inbox: &Receiver<ToWorker>,
    signal: &Signal,
    control: &WorkerControl,
) {
    loop {
        while let Ok(msg) = inbox.try_recv() {
            match msg {
                ToWorker::Terminate => {
                    control.terminated.store(true, Ordering::Release);
                    return;
                }
                ToWorker::Message(cloned) => {
                    if !ws.port_closed.get()
                        && let Some(port) = ws.parent_port.borrow().clone()
                    {
                        match cloned.to_value(runtime.context()) {
                            Ok(val) => {
                                if let Err(err) = invoke(
                                    &port.into(),
                                    "emit",
                                    &[js_text("message"), val],
                                    runtime.context(),
                                ) {
                                    crate::report(runtime.context(), &err);
                                }
                            }
                            Err(err) => crate::report(runtime.context(), &err),
                        }
                        runtime.run_microtasks();
                    }
                }
            }
            if ws.exiting_requested.load(Ordering::Acquire)
                || control.terminated.load(Ordering::Acquire)
            {
                return;
            }
        }

        runtime.run_due();
        runtime.run_workers();
        if ws.exiting_requested.load(Ordering::Acquire)
            || control.terminated.load(Ordering::Acquire)
        {
            return;
        }

        if worker_alive(runtime, ws) {
            let wait = runtime
                .next_due()
                .map(|due| Duration::from_secs_f64(((due - runtime.now()) / 1000.).max(0.)));
            signal.wait(wait);
            continue;
        }

        let context = runtime.context();
        let code = crate::process::exit_code(context);
        let process = crate::native::global(context, "process").unwrap_or_default();
        if let Err(err) = invoke(
            &process,
            "emit",
            &[js_text("beforeExit"), code.into()],
            context,
        ) {
            crate::report(context, &err);
        }
        runtime.run_microtasks();
        runtime.run_due();
        runtime.run_workers();
        if ws.exiting_requested.load(Ordering::Acquire)
            || control.terminated.load(Ordering::Acquire)
        {
            return;
        }
        if worker_alive(runtime, ws) || runtime.next_due().is_some_and(|due| due <= runtime.now()) {
            continue;
        }
        return;
    }
}

// ─── Parent-side polling ────────────────────────────────────────────────────────────────────

fn gather(context: &Context) {
    let state = shared(context);
    let mut workers = state.node_workers.borrow_mut();
    for slot in workers.iter_mut() {
        while let Ok(ev) = slot.from.try_recv() {
            slot.heard.push_back(ev);
        }
    }
}

/// Whether any ref'd `worker_threads.Worker` is still running or has undelivered events.
pub(crate) fn alive(context: &Context) -> bool {
    gather(context);
    shared(context)
        .node_workers
        .borrow()
        .iter()
        .any(|w| (w.refed && w.exited.is_none()) || !w.heard.is_empty())
}

/// Whether any `worker_threads.Worker` already has an event ready for immediate delivery.
pub(crate) fn has_pending(context: &Context) -> bool {
    gather(context);
    shared(context)
        .node_workers
        .borrow()
        .iter()
        .any(|w| !w.heard.is_empty())
}

/// Dispatches queued `worker_threads.Worker` events (`online`, `message`, `error`, `exit`) on the
/// parent isolate thread. Returns `true` if any event was dispatched.
pub(crate) fn poll(context: &mut Context) -> bool {
    gather(context);
    let mut busy = false;
    loop {
        let next = {
            let state = shared(context);
            let mut workers = state.node_workers.borrow_mut();
            let mut found = None;
            for slot in workers.iter_mut() {
                if let Some(ev) = slot.heard.pop_front() {
                    let resolvers = if matches!(ev, FromWorker::Exit(_)) {
                        if let FromWorker::Exit(code) = ev {
                            slot.exited = Some(code);
                        }
                        std::mem::take(&mut slot.terminate_resolvers)
                    } else {
                        Vec::new()
                    };
                    found = Some((slot.id, slot.object.clone(), ev, resolvers));
                    break;
                }
            }
            found
        };
        let Some((id, obj, ev, resolvers)) = next else {
            break;
        };
        busy = true;
        let obj_val: JsValue = obj.clone().into();
        match ev {
            FromWorker::Online => {
                if let Err(err) = invoke(&obj_val, "emit", &[js_text("online")], context) {
                    crate::report(context, &err);
                }
            }
            FromWorker::Message(cloned) => match cloned.to_value(context) {
                Ok(val) => {
                    if let Err(err) = invoke(&obj_val, "emit", &[js_text("message"), val], context)
                    {
                        crate::report(context, &err);
                    }
                }
                Err(err) => crate::report(context, &err),
            },
            FromWorker::Error {
                name,
                message,
                stack,
                code,
            } => {
                let err_obj = boa_engine::JsNativeError::error()
                    .with_message(message)
                    .into_opaque(context);
                let _ = err_obj.set(js_string!("name"), js_text(&name), false, context);
                if let Some(stack) = stack {
                    let _ = err_obj.set(js_string!("stack"), js_text(&stack), false, context);
                }
                if let Some(code) = code {
                    let _ = err_obj.set(js_string!("code"), js_text(&code), false, context);
                }
                let err_val: JsValue = err_obj.into();
                let listeners = invoke(&obj_val, "listenerCount", &[js_text("error")], context)
                    .ok()
                    .and_then(|v| v.as_number())
                    .unwrap_or(0.0);
                if listeners > 0.0 {
                    if let Err(err) =
                        invoke(&obj_val, "emit", &[js_text("error"), err_val], context)
                    {
                        crate::report(context, &err);
                    }
                } else {
                    crate::report(context, &JsError::from_opaque(err_val));
                }
            }
            FromWorker::Exit(code) => {
                let _ = obj.set(js_string!("threadId"), -1, false, context);
                if let Err(err) = invoke(&obj_val, "emit", &[js_text("exit"), code.into()], context)
                {
                    crate::report(context, &err);
                }
                for resolve in resolvers {
                    let _ = resolve.call(&JsValue::undefined(), &[code.into()], context);
                }
                shared(context)
                    .node_workers
                    .borrow_mut()
                    .retain(|w| w.id != id || !w.heard.is_empty());
            }
        }
    }
    busy
}
