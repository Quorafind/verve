//! `utilityProcess` (Electron 39 main-process API) and `process.parentPort` inside the spawned
//! utility isolate.
//!
//! Each `utilityProcess.fork(modulePath[, args][, options])` spawns an independent Verve
//! [`Isolate`] on its own OS thread, inheriting the app's `.asar` VFS overlay and Node
//! permissions, wired to the main process through [`remote_port_pair`].

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use boa_engine::builtins::promise::PromiseState;
use boa_engine::object::builtins::JsPromise;
use boa_engine::{Context, JsData, JsObject, JsResult, JsString, JsValue, js_string};
use boa_heap::Trace;
use verve::clone::Cloned;
use verve::events::emitter_init;
use verve::isolate::{Guest, Health, InterruptHandle, Isolate, Options as IsolateOptions, Outbox};
use verve::messaging::{PortEnd, PortEvent, remote_port_pair};
use verve::native::{self, ClassSpec, arg, js_text};
use verve::{ExitBehavior, Level, ProcessInfo, Runtime, UncaughtBehavior};

use super::define::{self, Args, Fields};
use super::message_port_main::{self, Invalid};
use super::shared;
use crate::beat;
use crate::hub::Hub;
use crate::ipc;

/// Stack size for utility isolates (matches main/renderer isolates).
const UTILITY_STACK: usize = 16 * 1024 * 1024;
/// Idle poll interval for utility isolates.
const UTILITY_IDLE: Duration = Duration::from_millis(50);
/// Maximum messages pumped from one utility child per main-process beat.
const PER_BEAT: usize = 1000;

/// Monotonic non-zero virtual PID generator for utility processes.
static NEXT_PID: AtomicU32 = AtomicU32::new(10_000);

/// Main-process registry of live `UtilityProcess` handles.
#[derive(Default)]
struct UtilityRegistry {
    active: RefCell<Vec<JsObject>>,
    prototype: RefCell<Option<JsObject>>,
    waker: RefCell<Option<verve::Waker>>,
}

/// Lifecycle notifications sent from [`UtilityGuest`] to the main process.
enum UtilityEvent {
    Spawned,
    Exited(i32),
}

/// Native state held by a `UtilityProcess` JS instance in the main process.
#[derive(Trace, JsData)]
struct UtilityData {
    #[boa_heap(ignore)]
    state: RefCell<ChildState>,
}

struct ChildState {
    pid: u32,
    isolate: Option<Isolate<UtilityGuest>>,
    port: Option<PortEnd>,
    spawn_pending: bool,
    spawn_emitted: bool,
    exit_code: Option<i32>,
    exited: bool,
}

/// Configuration passed into the utility isolate thread.
struct UtilityConfig {
    module_path: PathBuf,
    args: Vec<String>,
    cwd: Option<PathBuf>,
    env: Option<Vec<(String, String)>>,
    exec_argv: Vec<String>,
    service_name: Option<String>,
    allow_loading_unsigned_libraries: bool,
}

fn registry(context: &mut Context) -> Rc<UtilityRegistry> {
    if let Some(reg) = context.get_data::<Rc<UtilityRegistry>>() {
        return Rc::clone(reg);
    }
    let made = Rc::new(UtilityRegistry::default());
    context.insert_data(Rc::clone(&made));
    made
}

/// Installs the main process's wake callback so utility process events prompt a beat immediately.
pub(crate) fn set_waker(context: &mut Context, waker: verve::Waker) {
    *registry(context).waker.borrow_mut() = Some(waker);
}

fn wake_main(context: &mut Context) {
    let waker = registry(context).waker.borrow().clone();
    if let Some(waker) = waker {
        waker();
    }
}

/// Retires all live utility isolates when the app shuts down.
pub(crate) fn shutdown(context: &mut Context) {
    let Some(reg) = context.get_data::<Rc<UtilityRegistry>>().cloned() else {
        return;
    };
    let children = std::mem::take(&mut *reg.active.borrow_mut());
    for child in children {
        let _ = with_child(&child.into(), |state| {
            if let Some(iso) = state.isolate.take() {
                iso.retire();
            }
            state.port = None;
            state.exited = true;
        });
    }
}

/// `require('electron').utilityProcess`.
pub(crate) fn make(context: &mut Context) -> JsResult<JsValue> {
    let module = native::object(context);
    native::exports(context, &module, &[("fork", 1, fork_process)])?;
    Ok(module.into())
}

fn child_prototype(context: &mut Context) -> JsResult<JsObject> {
    let reg = registry(context);
    if let Some(proto) = reg.prototype.borrow().clone() {
        return Ok(proto);
    }
    let emitter = define::emitter(context)?;
    let (_, prototype) = native::class(
        context,
        ClassSpec {
            name: "UtilityProcess",
            parent: Some(&emitter),
            methods: &[("postMessage", 1, post_message), ("kill", 0, kill_child)],
            accessors: &[("pid", pid_getter, None)],
            ..ClassSpec::default()
        },
    )?;
    *reg.prototype.borrow_mut() = Some(prototype.clone());
    Ok(prototype)
}

fn with_child<T>(this: &JsValue, f: impl FnOnce(&mut ChildState) -> T) -> JsResult<T> {
    define::with_data(this, |data: &UtilityData| f(&mut data.state.borrow_mut()))
}

// ─── Main-process API ────────────────────────────────────────────────────────────────────────

/// `utilityProcess.fork(modulePath[, args][, options])`.
fn fork_process(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let config = parse_fork_config(args, context)?;
    let (main_end, child_end) = remote_port_pair();
    let reg = registry(context);
    let main_waker = reg.waker.borrow().clone();
    if let Some(waker) = main_waker.clone() {
        main_end.set_waker(waker);
    }

    let pid = NEXT_PID.fetch_add(1, Ordering::Relaxed);
    let thread_name = config
        .service_name
        .as_deref()
        .filter(|s| !s.is_empty())
        .map_or_else(|| format!("utility-{pid}"), |s| format!("utility-{s}"));
    let hub = Arc::clone(&shared(context).hub);
    let wake_iso = move || {
        if let Some(waker) = &main_waker {
            waker();
        }
    };

    let spawned = Isolate::spawn(
        IsolateOptions {
            name: thread_name,
            stack_size: UTILITY_STACK,
            idle: UTILITY_IDLE,
        },
        move || UtilityGuest::new(hub, config, child_end),
        wake_iso,
    );

    let state = match spawned {
        Ok(isolate) => {
            let poke = isolate.poker();
            isolate.send(move |guest, out| guest.start(poke, out));
            ChildState {
                pid,
                isolate: Some(isolate),
                port: Some(main_end),
                spawn_pending: false,
                spawn_emitted: false,
                exit_code: None,
                exited: false,
            }
        }
        Err(error) => {
            crate::log::stderr!("electron: utilityProcess failed to spawn: {error}");
            ChildState {
                pid,
                isolate: None,
                port: None,
                spawn_pending: false,
                spawn_emitted: true,
                exit_code: Some(1),
                exited: false,
            }
        }
    };

    let proto = child_prototype(context)?;
    let child = JsObject::from_proto_and_data_in(
        proto,
        UtilityData {
            state: RefCell::new(state),
        },
        context.heap_mut(),
    );
    emitter_init(&child, &[], context)?;
    reg.active.borrow_mut().push(child.clone());
    wake_main(context);
    Ok(child.into())
}

fn parse_fork_config(args: &[JsValue], context: &mut Context) -> JsResult<UtilityConfig> {
    let wanted = Args::new(args);
    wanted.require(1)?;
    let module_raw = wanted.string(0, "modulePath", context)?;
    let (argv, options_val) = split_fork_args(args, context)?;
    let options_obj = options_val.as_object();
    let fields = Fields::new(options_obj.as_ref());

    let main_cwd = main_process_cwd(context);
    let module_path = resolve_path(&main_cwd, &module_raw);
    let cwd = fields
        .string("cwd", context)?
        .map(|raw| resolve_path(&main_cwd, &raw))
        .or(Some(main_cwd));
    let env = match fields.object("env", context)? {
        Some(obj) => Some(read_env_object(&obj, context)?),
        None => read_main_env(context),
    };
    let exec_argv = read_string_array(options_obj.as_ref(), "execArgv", context)?;
    let service_name = fields.string("serviceName", context)?;
    let allow_loading_unsigned_libraries =
        fields.bool("allowLoadingUnsignedLibraries", false, context)?;

    Ok(UtilityConfig {
        module_path,
        args: argv,
        cwd,
        env,
        exec_argv,
        service_name,
        allow_loading_unsigned_libraries,
    })
}

fn split_fork_args(args: &[JsValue], context: &mut Context) -> JsResult<(Vec<String>, JsValue)> {
    let second = arg(args, 1);
    if second.as_object().is_some_and(|o| o.is_array()) {
        let mut out = Vec::new();
        for item in native::list_of(&second, context)? {
            out.push(native::text_of(&item, context)?);
        }
        Ok((out, arg(args, 2)))
    } else if second.is_object() {
        Ok((Vec::new(), second))
    } else {
        Ok((Vec::new(), arg(args, 2)))
    }
}

fn read_string_array(
    obj: Option<&JsObject>,
    field: &str,
    context: &mut Context,
) -> JsResult<Vec<String>> {
    let Some(obj) = obj else {
        return Ok(Vec::new());
    };
    let val = obj.get(JsString::from(field), context)?;
    if !val.as_object().is_some_and(|o| o.is_array()) {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    for item in native::list_of(&val, context)? {
        out.push(native::text_of(&item, context)?);
    }
    Ok(out)
}

fn read_env_object(obj: &JsObject, context: &mut Context) -> JsResult<Vec<(String, String)>> {
    let mut pairs = Vec::new();
    for (k, v) in define::entries_of(obj, context)? {
        if !v.is_undefined() {
            pairs.push((k, native::text_of(&v, context)?));
        }
    }
    Ok(pairs)
}

fn read_main_env(context: &mut Context) -> Option<Vec<(String, String)>> {
    let process = native::global(context, "process").ok()?;
    let env = native::get(&process, "env", context).ok()?.as_object()?;
    read_env_object(&env, context).ok()
}

fn main_process_cwd(context: &mut Context) -> PathBuf {
    let from_js = native::global(context, "process")
        .and_then(|p| native::invoke(&p, "cwd", &[], context))
        .and_then(|v| native::text_of(&v, context));
    match from_js {
        Ok(dir) if !dir.is_empty() => PathBuf::from(dir),
        _ => std::env::current_dir().unwrap_or_default(),
    }
}

fn resolve_path(base: &Path, raw: &str) -> PathBuf {
    let path = Path::new(raw);
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        base.join(path)
    }
}

fn pid_getter(this: &JsValue, _: &[JsValue], _: &mut Context) -> JsResult<JsValue> {
    with_child(this, |state| {
        if state.exited {
            JsValue::undefined()
        } else {
            JsValue::from(state.pid)
        }
    })
}

fn post_message(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let live = with_child(this, |state| !state.exited && state.port.is_some())?;
    if !live {
        return Ok(JsValue::undefined());
    }
    let message = ipc::clone(&arg(args, 0), context)?;
    let ports = message_port_main::take_ports(&arg(args, 1), Invalid::Port, None, context)?;
    with_child(this, |state| {
        if let Some(port) = state.port.as_ref().filter(|_| !state.exited) {
            port.send(message, ports);
        }
    })?;
    Ok(JsValue::undefined())
}

fn kill_child(this: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let killed = with_child(this, |state| {
        if state.exited || state.exit_code.is_some() {
            return false;
        }
        let Some(iso) = state.isolate.take() else {
            return false;
        };
        iso.retire();
        state.port = None;
        state.exit_code = Some(1);
        true
    })?;
    if killed {
        wake_main(context);
    }
    Ok(killed.into())
}

// ─── Main-process event pumping ──────────────────────────────────────────────────────────────

/// Drains lifecycle and message events from all active utility processes into the main isolate.
pub(crate) fn pump(context: &mut Context) -> bool {
    let Some(reg) = context.get_data::<Rc<UtilityRegistry>>().cloned() else {
        return false;
    };
    let children = reg.active.borrow().clone();
    let mut heard = false;
    for child in &children {
        heard |= pump_child(child, context);
    }
    reg.active
        .borrow_mut()
        .retain(|child| with_child(&child.clone().into(), |state| !state.exited).unwrap_or(false));
    heard
}

enum NextStep {
    Spawn,
    Message(Cloned, Vec<PortEnd>),
    Exit(i32),
}

fn pump_child(child: &JsObject, context: &mut Context) -> bool {
    let mut heard = false;
    for _ in 0..PER_BEAT {
        let step = with_child(&child.clone().into(), next_step).ok().flatten();
        let Some(step) = step else {
            return heard;
        };
        heard = true;
        let emitted = match step {
            NextStep::Spawn => define::emit(context, child, "spawn", &[]),
            NextStep::Message(data, ends) => emit_child_message(child, &data, ends, context),
            NextStep::Exit(code) => define::emit(context, child, "exit", &[code.into()]),
        };
        define::report(context, emitted);
    }
    wake_main(context);
    heard
}

fn next_step(state: &mut ChildState) -> Option<NextStep> {
    if let Some(iso) = state.isolate.as_ref() {
        for event in iso.take_events() {
            match event {
                UtilityEvent::Spawned => state.spawn_pending = true,
                UtilityEvent::Exited(code) => {
                    if state.exit_code.is_none() {
                        state.exit_code = Some(code);
                    }
                }
            }
        }
        if matches!(iso.health(), Health::Dead(_)) && state.exit_code.is_none() {
            state.exit_code = Some(1);
        }
    }
    if state.spawn_pending && !state.spawn_emitted {
        state.spawn_emitted = true;
        return Some(NextStep::Spawn);
    }
    if let Some(port) = state.port.as_ref()
        && let Some(PortEvent::Message(data, ends)) = port.receive()
    {
        return Some(NextStep::Message(data, ends));
    }
    if let Some(code) = state.exit_code.take()
        && !state.exited
    {
        state.exited = true;
        if let Some(iso) = state.isolate.take() {
            iso.retire();
        }
        state.port = None;
        return Some(NextStep::Exit(code));
    }
    None
}

fn emit_child_message(
    child: &JsObject,
    data: &Cloned,
    ends: Vec<PortEnd>,
    context: &mut Context,
) -> JsResult<()> {
    let value = data.to_value(context)?;
    if ends.is_empty() {
        define::emit(context, child, "message", &[value])
    } else {
        let ports = message_port_main::adopt_all(ends, context)?;
        define::emit(context, child, "message", &[value, ports])
    }
}

// ─── Utility isolate guest ───────────────────────────────────────────────────────────────────

struct UtilityGuest {
    runtime: Runtime,
    hub: Arc<Hub>,
    config: UtilityConfig,
    child_end: Option<PortEnd>,
    explicit_exit: Arc<Mutex<Option<i32>>>,
    esm_promise: Option<JsPromise>,
    started: bool,
    finished: bool,
}

impl UtilityGuest {
    fn new(hub: Arc<Hub>, config: UtilityConfig, child_end: PortEnd) -> Self {
        let mut runtime = Runtime::new();
        hub.set_up_code_cache(&mut runtime, "utility");
        let _ = config.allow_loading_unsigned_libraries;
        runtime.set_permissions(verve::Permissions {
            child_process: true,
            addon: true,
            ..verve::Permissions::all()
        });
        runtime.set_vfs(hub.overlay());

        let explicit_exit: Arc<Mutex<Option<i32>>> = Arc::new(Mutex::new(None));
        let exit_slot = Arc::clone(&explicit_exit);
        let uncaught_slot = Arc::clone(&explicit_exit);
        let launch = hub.launch();
        let default = ProcessInfo::default();
        let mut argv = vec![
            default.exec_path.clone(),
            config.module_path.to_string_lossy().into_owned(),
        ];
        argv.extend(config.args.iter().cloned());
        let title = config
            .service_name
            .clone()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "node".into());
        let info = ProcessInfo {
            title,
            process_type: Some("utility".into()),
            argv,
            exec_argv: config.exec_argv.clone(),
            resources_path: Some(launch.resources_path.to_string_lossy().into_owned()),
            exit: ExitBehavior::Host(Arc::new(move |code| {
                let mut slot = exit_slot.lock().unwrap_or_else(|p| p.into_inner());
                if slot.is_none() {
                    *slot = Some(code);
                }
            })),
            on_uncaught: UncaughtBehavior::Report(Arc::new(move |line| {
                crate::log::stderr!("utilityProcess uncaught exception:\n{line}");
                let mut slot = uncaught_slot.lock().unwrap_or_else(|p| p.into_inner());
                if slot.is_none() {
                    *slot = Some(1);
                }
            })),
            ..default
        };
        if let Err(error) = runtime.set_process_info(info) {
            crate::log::stderr!("electron: utility process setup failed: {error}");
        }

        let log_hub = Arc::downgrade(&hub);
        runtime.set_console_sink(Some(Box::new(move |level, text, _| {
            if let Some(hub) = log_hub.upgrade() {
                hub.log_console(None, text);
            }
            match level {
                Level::Warn | Level::Error => crate::log::stderr!("{text}"),
                _ => crate::log::stdout!("{text}"),
            }
        })));

        Self {
            runtime,
            hub,
            config,
            child_end: Some(child_end),
            explicit_exit,
            esm_promise: None,
            started: false,
            finished: false,
        }
    }

    fn start(&mut self, waker: verve::Waker, out: &mut Outbox<UtilityEvent>) {
        message_port_main::set_waker(self.runtime.context(), waker.clone());
        self.runtime.set_waker(Some(waker));
        if let Err(error) = self.configure_environment() {
            crate::log::stderr!("electron: utilityProcess environment error: {error}");
            out.push(UtilityEvent::Spawned);
            self.finish(1, out);
            return;
        }
        out.push(UtilityEvent::Spawned);
        self.run_entry(out);
        self.started = true;
        self.check_completion(out);
    }

    fn configure_environment(&mut self) -> JsResult<()> {
        let context = self.runtime.context();
        let process = native::global(context, "process")?;
        if let Some(end) = self.child_end.take() {
            let parent_port = message_port_main::new_port(context, end)?;
            if let Some(proc_obj) = process.as_object() {
                proc_obj.set(js_string!("parentPort"), parent_port, false, context)?;
            }
        }
        if let Some(env_pairs) = &self.config.env {
            let env_obj = native::object(context);
            for (k, v) in env_pairs {
                env_obj.set(JsString::from(k.as_str()), js_text(v), false, context)?;
            }
            if let Some(proc_obj) = process.as_object() {
                proc_obj.set(js_string!("env"), env_obj, false, context)?;
            }
        }
        if let Some(cwd) = &self.config.cwd {
            let text = js_text(&cwd.to_string_lossy());
            native::invoke(&process, "chdir", &[text], context)?;
        }
        Ok(())
    }

    fn run_entry(&mut self, out: &mut Outbox<UtilityEvent>) {
        let path = self.config.module_path.clone();
        let source = match self.hub.read_text(&path) {
            Ok(source) => source,
            Err(error) => {
                crate::log::stderr!(
                    "utilityProcess: Cannot find module '{}': {error}",
                    path.display()
                );
                return self.finish(1, out);
            }
        };
        let is_mjs = path
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("mjs"));
        if is_mjs {
            match self.runtime.load_esm(&path, &source) {
                Ok(promise) => self.esm_promise = Some(promise),
                Err(error) => {
                    if self.take_explicit_exit().is_none() {
                        crate::log::stderr!("utilityProcess ESM error: {error}");
                        return self.finish(1, out);
                    }
                }
            }
            return;
        }
        if let Err(error) = self.runtime.run_module(&path, &source) {
            if let Some(code) = self.take_explicit_exit() {
                self.runtime.interrupt_handle().clear();
                return self.finish(code, out);
            }
            if is_async_module_error(self.runtime.context(), &error) {
                match self.runtime.load_esm(&path, &source) {
                    Ok(promise) => {
                        self.esm_promise = Some(promise);
                        return;
                    }
                    Err(esm_err) => {
                        crate::log::stderr!("utilityProcess ESM error: {esm_err}");
                        return self.finish(1, out);
                    }
                }
            }
            verve::report(self.runtime.context(), &error);
            self.finish(1, out);
        }
    }

    fn take_explicit_exit(&self) -> Option<i32> {
        self.explicit_exit
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take()
    }

    fn check_completion(&mut self, out: &mut Outbox<UtilityEvent>) {
        if self.finished {
            return;
        }
        if let Some(code) = self.take_explicit_exit() {
            self.runtime.interrupt_handle().clear();
            return self.finish(code, out);
        }
        if let Some(promise) = &self.esm_promise {
            match promise.state() {
                PromiseState::Pending => return,
                PromiseState::Fulfilled(_) => self.esm_promise = None,
                PromiseState::Rejected(reason) => {
                    let err = boa_engine::JsError::from_opaque(reason);
                    verve::report(self.runtime.context(), &err);
                    self.esm_promise = None;
                    return self.finish(1, out);
                }
            }
        }
        if !self.started {
            return;
        }
        let still_alive = message_port_main::has_active_ports(self.runtime.context())
            || self.runtime.timer_count() > 0
            || beat::next_due(&self.runtime).is_some();
        if !still_alive {
            let code = read_process_exit_code(self.runtime.context());
            self.finish(code, out);
        }
    }

    fn finish(&mut self, code: i32, out: &mut Outbox<UtilityEvent>) {
        if self.finished {
            return;
        }
        self.finished = true;
        self.runtime.flush_code_cache();
        out.push(UtilityEvent::Exited(code));
    }
}

fn is_async_module_error(context: &mut Context, error: &boa_engine::JsError) -> bool {
    let Ok(val) = error.clone().into_opaque(context) else {
        return false;
    };
    let Ok(code) = native::get(&val, "code", context) else {
        return false;
    };
    code.as_string()
        .is_some_and(|s| s.to_std_string_escaped() == "ERR_REQUIRE_ASYNC_MODULE")
}

fn read_process_exit_code(context: &mut Context) -> i32 {
    let Ok(process) = native::global(context, "process") else {
        return 0;
    };
    let Ok(code) = native::get(&process, "exitCode", context) else {
        return 0;
    };
    code.as_number().map_or(0, |n| n as i32)
}

impl Guest for UtilityGuest {
    type View = ();
    type Event = UtilityEvent;

    fn tick(&mut self) {
        if self.finished {
            return;
        }
        beat::run(&mut self.runtime);
        if message_port_main::pump(self.runtime.context()) {
            self.runtime.run_microtasks();
        }
    }

    fn next_due(&self) -> Option<Duration> {
        if self.finished {
            return None;
        }
        beat::next_due(&self.runtime)
    }

    fn drain(&mut self, out: &mut Outbox<Self::Event>) {
        self.check_completion(out);
    }

    fn publish(&mut self, _applied: u64, _ran: bool) -> Option<()> {
        None
    }

    fn interrupt_handle(&mut self) -> Option<InterruptHandle> {
        Some(self.runtime.interrupt_handle())
    }

    fn shutdown(&mut self) {
        self.runtime.flush_code_cache();
    }
}
