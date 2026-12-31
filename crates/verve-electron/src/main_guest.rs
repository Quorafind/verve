//! The browser process: one isolate, running the app's own script with `require('electron')`
//! answering the browser-process API.
//!
//! Nothing here waits for anything. What the shell and the pages say arrives as jobs on this
//! isolate's thread, and is turned into the events the API's objects emit; what the script asks
//! of them leaves through the [`Hub`]. The app ends the way Electron's does: when it is told to
//! (`app.quit()`, `app.exit()`, `process.exit()`, the last window closing with nobody to say
//! otherwise) — an idle main process with no window stays up, waiting for events.

use std::path::Path;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use verve::browser_net::RequestSource;
use verve::isolate::{Guest, InterruptHandle, Outbox};
use verve::native;
use verve::{Level, ProcessInfo, Runtime, UncaughtBehavior};

use crate::api::{
    self, MainState, app, define, global_shortcut, input_events, menu_state, navigation,
    page_events, protocol_serve, tray, web_contents, window_events, window_lifecycle, window_open,
};
use crate::beat;
use crate::hub::{Hub, Program};
use crate::ids::{ContentsId, WindowId};
use crate::launcher::Target;
use crate::msg::{AppEvent, FromRenderer, FromShell, LoadOptions, PageEvent, ToShell, WindowEvent};
use crate::probe;

/// The browser process: its runtime, the API the app's script calls, and what ends the app.
pub struct MainGuest {
    runtime: Runtime,
    hub: Arc<Hub>,
    api: Rc<MainState>,
    /// The code the app ends with when its script could not run at all.
    failed: Option<i32>,
    /// When the collector next looks for `sendSync` events let go without an answer.
    sweep_at: Option<Instant>,
    /// When the pages are next asked whether they are still answering.
    beat_at: Instant,
    idle: verve_page::IdleSweep,
    /// What the main process tells the memory trace, when `VERVE_TRACE_MEMORY` is on.
    mem: Option<crate::memtrace::Source>,
}

impl MainGuest {
    /// The browser process, ready to run `program` — the first job the Hub sends it ([`run`]),
    /// so the isolate has its interrupt handle and the Hub its handle on the isolate before the
    /// script's first line.
    ///
    /// [`run`]: MainGuest::run
    pub fn new(hub: Arc<Hub>) -> Self {
        crate::trace::mark(crate::trace::Point::MainThread);
        crate::trace::set_role(format_args!("main"));
        verve::timing::set_main();
        let mut runtime = Runtime::new();
        hub.start_js_profile(&mut runtime, "main");
        hub.set_up_code_cache(&mut runtime, "main");
        crate::trace::mark(crate::trace::Point::MainRuntime);
        // The browser process may reach any network and start programs, as Electron's does (it has
        // all of Node). `Permissions::all()` leaves `child_process` out: a page's realm, a preload
        // and a utility process are given their own permissions elsewhere, and keep them.
        runtime.set_permissions(verve::Permissions {
            child_process: true,
            addon: true,
            ..verve::Permissions::all()
        });
        set_up_process(&mut runtime, &hub);
        runtime.set_vfs(hub.overlay());
        let api = api::install_state(&mut runtime, Arc::clone(&hub));
        if let Err(error) = api::process::install(runtime.context())
            .and_then(|()| api::linked_bindings::install(runtime.context()))
        {
            crate::log::stderr!("electron: process could not be set up: {error}");
        }
        crate::trace::mark(crate::trace::Point::MainGuestReady);
        Self {
            runtime,
            hub,
            api,
            failed: None,
            sweep_at: None,
            beat_at: Instant::now() + HEARTBEAT,
            idle: verve_page::IdleSweep::new(Instant::now()),
            mem: crate::memtrace::source("main"),
        }
    }

    fn maybe_idle_sweep(&mut self) {
        if self.idle.delay(false) == Some(Duration::ZERO) {
            self.idle.sweep_runtime(&mut self.runtime);
        }
    }

    /// Says what the main process holds to the memory trace, if it is on and a second has gone.
    fn say_memory(&self) {
        let Some(source) = self.mem.as_ref().filter(|source| source.due()) else {
            return;
        };
        let mut fields = crate::memtrace::gc(&self.runtime);
        fields.extend(crate::memtrace::code_cache(&self.runtime));
        source.set(fields);
    }

    /// Runs garbage collection on the main process's JavaScript heap.
    pub fn collect_gc(&mut self) {
        self.runtime.collect_garbage();
    }

    /// Lets work finished on another thread — a socket, a worker — wake the isolate.
    pub fn set_waker(&mut self, waker: verve::Waker) {
        api::message_port_main::set_waker(self.runtime.context(), waker.clone());
        api::utility_process::set_waker(self.runtime.context(), waker.clone());
        self.runtime.set_waker(Some(waker));
    }

    /// Runs the program, then tells the app it has finished launching. A script that cannot be
    /// found ends the app with code 1, as Electron's `MODULE_NOT_FOUND` does; one that throws is
    /// reported the way an uncaught error is (to an `uncaughtException` listener, else the error
    /// box) and the app goes on, as Electron's does.
    pub fn run(&mut self, program: Program) {
        self.idle.note_activity();
        crate::trace::mark(crate::trace::Point::MainRun);
        self.emit_process("loaded");
        match program {
            Program::Script(entry) => self.run_script(&entry),
            Program::DefaultApp(url) => {
                if let Err(error) = self.run_default_app(url) {
                    crate::log::stderr!("electron: {error}");
                }
            }
        }
        app::will_finish_launching(self.runtime.context());
    }

    fn run_script(&mut self, entry: &Path) {
        for module in self.hub.launch().requires.clone() {
            if let Err(error) = self.runtime.require(&module) {
                return self.cannot_start(&error);
            }
        }
        let source = match self.hub.read_text(entry) {
            Ok(source) => source,
            Err(error) => {
                let message = format!("Cannot find module '{}': {error}", entry.display());
                return self.cannot_start(&message);
            }
        };
        crate::trace::mark(crate::trace::Point::MainScriptStart);
        if let Err(error) = self.runtime.run_module(entry, &source) {
            crate::log::stderr!("App threw an error during load");
            let context = self.runtime.context();
            let missing = error_code(context, &error).as_deref() == Some("MODULE_NOT_FOUND");
            verve::report(context, &error);
            if missing {
                self.failed = Some(1);
            }
        }
    }

    /// The app cannot start at all: said on standard error and in the error box, and it ends with 1.
    fn cannot_start(&mut self, message: &str) {
        crate::log::stderr!(
            "App threw an error during load
{message}"
        );
        self.hub.error_box(
            "A JavaScript error occurred in the main process".into(),
            format!(
                "Uncaught Exception:
{message}"
            ),
        );
        self.failed = Some(1);
    }

    /// Electron's default app: a window, on `url` or on the welcome page.
    /// The welcome page, and only it, has `nodeIntegration`: its script asks this process, over IPC,
    /// to start an app dropped on it, and the handler is the main script of the default app
    /// (docs P40, 12.2). A page the user asked for is not given that.
    fn run_default_app(&mut self, url: Option<String>) -> Result<(), String> {
        let welcome = url.is_none();
        let url = url.unwrap_or_else(crate::launcher::welcome_page_url);
        if welcome {
            let (name, script) = crate::launcher::welcome_main_script();
            self.runtime
                .run_module(&name, script)
                .map_err(|error| format!("the welcome page's main script: {error}"))?;
        }
        let electron = self.runtime.require("electron")?;
        let context = self.runtime.context();
        let open = |context: &mut boa_engine::Context| -> boa_engine::JsResult<()> {
            let class = native::get(&electron, "BrowserWindow", context)?;
            let mut fields = vec![("width", 800.into()), ("height", 600.into())];
            if welcome {
                let node = [
                    ("nodeIntegration", true.into()),
                    ("contextIsolation", false.into()),
                    ("sandbox", false.into()),
                ];
                fields.push(("webPreferences", define::record(context, &node)?.into()));
            }
            let options = define::record(context, &fields)?;
            let window = class
                .as_constructor()
                .ok_or_else(|| native::type_error("BrowserWindow is not a constructor"))?
                .construct(&[options.into()], None, context)?;
            native::invoke(&window.into(), "loadURL", &[native::js_text(&url)], context)?;
            Ok(())
        };
        open(context).map_err(|error| error.to_string())
    }

    fn emit_process(&mut self, event: &str) {
        define::emit_process(self.runtime.context(), event, &[]);
    }

    /// `'devtools-opened'` or `'devtools-closed'` of page `contents`, heard after the call that
    /// asked for it returned.
    pub(crate) fn devtools_event(&mut self, contents: ContentsId, event: &str) {
        let said = api::devtools::said(self.runtime.context(), contents, event);
        api::define::report(self.runtime.context(), said);
        self.runtime.run_microtasks();
    }

    /// A notification `systemPreferences` listener `id` waits for.
    #[cfg(target_os = "macos")]
    pub(crate) fn notified(&mut self, id: u32, heard: &crate::os::notify::Heard) {
        self.idle.note_activity();
        api::system_preferences::mac::heard(self.runtime.context(), id, heard);
        self.runtime.run_microtasks();
    }

    /// The machine sleeps, wakes, locks or changes its power: `event` of `powerMonitor`.
    #[cfg(target_os = "macos")]
    pub(crate) fn power_changed(&mut self, event: &str, state: Option<&str>) {
        self.idle.note_activity();
        api::power::emit(self.runtime.context(), event, state);
        self.runtime.run_microtasks();
    }

    pub(crate) fn capture_result(
        &mut self,
        contents: ContentsId,
        call: u64,
        image: Option<crate::pixels::NativeImage>,
    ) {
        let context = self.runtime.context();
        api::shared(context)
            .calls
            .captured(context, contents, call, image);
        self.runtime.run_microtasks();
    }

    pub(crate) fn all_closed(&mut self) {
        app::quit::all_closed(self.runtime.context());
    }

    /// Evaluates `code` in the main process's realm, answering the result as JSON.
    pub fn eval(&mut self, code: &str) -> Result<String, String> {
        self.idle.note_activity();
        probe::evaluate(&mut self.runtime, code)
    }

    /// What the shell saw. The app's and the displays' events and the tray's bounds are told
    /// without a microtask checkpoint; a window's events end with the one `window_event` runs, and
    /// every other event is a task of Electron's main process and ends with one here.
    pub fn from_shell(&mut self, msg: FromShell) {
        self.idle.note_activity();
        let context = self.runtime.context();
        match msg {
            FromShell::Window { window, event } => return self.window_event(window, event),
            FromShell::App(event) => return app_event(context, event),
            FromShell::Displays(displays) => {
                return api::screen::displays_changed(context, &displays);
            }
            FromShell::TrayBounds { tray, bounds } => {
                return tray::bounds_changed(context, tray, bounds);
            }
            FromShell::DialogResult { call, result } => {
                api::dialog::answered(context, call, &result);
            }
            FromShell::Shortcut { id } => global_shortcut::pressed(context, id),
            FromShell::KeyForContents {
                contents,
                down,
                key,
            } => input_events::key_for(context, contents, down, key),
            FromShell::Page { contents, event } => {
                page_events::page_event(context, contents, event);
            }
            FromShell::Inspector { contents, event } => {
                let heard = api::devtools::window_event(context, contents, event);
                api::define::report(context, heard);
            }
            FromShell::MenuClicked {
                menu_item,
                window,
                triggered_by_accelerator,
                modifiers,
            } => menu_state::clicked(
                context,
                menu_item,
                window,
                triggered_by_accelerator,
                modifiers,
            ),
            FromShell::MenuWillShow { menu } => menu_state::will_show(context, menu),
            FromShell::MenuWillClose { menu, call } => {
                menu_state::will_close(context, menu, call);
            }
            FromShell::Tray {
                tray,
                event,
                bounds,
                position,
                modifiers,
            } => tray::happened(context, tray, event, (bounds, position), modifiers),
        }
        self.runtime.run_microtasks();
    }

    /// What a page said, told to the window that shows it and heard as the events of its
    /// `webContents`, each with the microtask checkpoint a task of Electron's main process ends
    /// with.
    pub fn from_renderer(&mut self, contents: ContentsId, event: FromRenderer) {
        self.idle.note_activity();
        let context = self.runtime.context();
        match event {
            FromRenderer::Ipc { .. }
            | FromRenderer::Invoke { .. }
            | FromRenderer::SendSync { .. }
            | FromRenderer::Post { .. } => {
                api::ipc_main::receive(context, contents, event);
                self.runtime.run_microtasks();
                self.sweep_at = api::ipc_main::watch_unanswered(self.runtime.context());
                return;
            }
            FromRenderer::Protocol { .. }
            | FromRenderer::ProtocolPull { .. }
            | FromRenderer::ProtocolCancel { .. }
            | FromRenderer::ProtocolRequest { .. }
            | FromRenderer::Navigating => protocol_family(context, contents, event),
            FromRenderer::Cookies { .. }
            | FromRenderer::WebRequest { .. }
            | FromRenderer::Permission { .. } => session_family(context, contents, event),
            _ => page_family(context, contents, event),
        }
        self.runtime.run_microtasks();
    }

    /// Asks the pages whether they still answer, once a [`HEARTBEAT`]; whether it did.
    fn take_beat(&mut self) -> bool {
        if Instant::now() < self.beat_at {
            return false;
        }
        self.beat_at = Instant::now() + HEARTBEAT;
        page_events::heartbeat(self.runtime.context());
        true
    }

    /// A window `destroy()` was called on is gone: its `'closed'` is heard, after the turn of the
    /// script that destroyed it.
    pub(crate) fn window_gone(&mut self, window: WindowId) {
        self.api.window_closed(self.runtime.context(), window);
        self.runtime.run_microtasks();
    }

    /// What the shell saw of a window, heard as its events.
    fn window_event(&mut self, window: WindowId, event: WindowEvent) {
        window_events::shell_event(self.runtime.context(), window, event);
        self.runtime.run_microtasks();
    }
}

/// What the shell saw of the app: `ready`, the theme, a second instance, and the platform's events.
fn app_event(context: &mut boa_engine::Context, event: AppEvent) {
    match event {
        AppEvent::Ready => app::ready(context),
        AppEvent::ThemeChanged { dark } => {
            api::native_theme::updated(context);
            app::platform_event(context, AppEvent::ThemeChanged { dark });
        }
        AppEvent::SecondInstance { argv, cwd, data } => {
            app::second_instance(context, &argv, &cwd, &data);
        }
        event => app::platform_event(context, event),
    }
}

/// What a page asked of the protocols it can reach.
#[inline(never)]
fn protocol_family(context: &mut boa_engine::Context, contents: ContentsId, event: FromRenderer) {
    match event {
        FromRenderer::Protocol {
            call,
            session,
            request,
        } => protocol_serve::from_page(context, contents, call, session, request),
        FromRenderer::ProtocolPull { call } => {
            protocol_serve::pull(context, protocol_serve::Asker::Page(contents), call);
        }
        FromRenderer::ProtocolCancel { call } => {
            protocol_serve::cancel(context, protocol_serve::Asker::Page(contents), call);
        }
        FromRenderer::ProtocolRequest { call, request } => {
            protocol_serve::from_loader(context, contents, call, request);
        }
        FromRenderer::Navigating => protocol_serve::cancel_all(context, contents),
        _ => {}
    }
}

/// What a page asked of its session: cookies, `webRequest` and permissions.
#[inline(never)]
fn session_family(context: &mut boa_engine::Context, contents: ContentsId, event: FromRenderer) {
    match event {
        FromRenderer::Cookies { session, changes } => {
            api::cookies::emit_changes(context, session, changes);
        }
        FromRenderer::WebRequest {
            call,
            session,
            stage,
            details,
        } => api::web_request::from_page(context, contents, (call, session), stage, &details),
        FromRenderer::Permission {
            call,
            session,
            permission,
            url,
            check_only,
        } => api::permissions::from_page(
            context,
            contents,
            (call, session),
            (&permission, &url, check_only),
        ),
        _ => {}
    }
}

/// What a page said about itself: its title, navigation, downloads, zoom and end.
#[inline(never)]
fn page_family(context: &mut boa_engine::Context, contents: ContentsId, event: FromRenderer) {
    match event {
        FromRenderer::Dom(request) => page_request(context, contents, request),
        FromRenderer::Goes(request, source) => page_goes(context, contents, request, source),
        FromRenderer::Lifecycle(event) => page_events::page_event(context, contents, event),
        FromRenderer::KeyUnhandled(key) => input_events::key_unhandled(context, contents, key),
        FromRenderer::BeforeUnloadReply { call, proceed } => {
            window_lifecycle::before_unload_reply(context, contents, call, proceed);
        }
        FromRenderer::UnloadReply { call } => {
            window_lifecycle::unload_reply(context, contents, call);
        }
        FromRenderer::Reload { url } => navigation::page_reloads(context, contents, url),
        FromRenderer::PreloadError {
            path,
            name,
            message,
        } => api::contents_ipc::preload_error(context, contents, path, name, message),
        FromRenderer::ZoomChanged(factor) => web_contents::zoom_changed(context, contents, factor),
        FromRenderer::ExecuteJavaScriptReply { call, result } => {
            api::shared(context)
                .calls
                .answer(context, contents, call, result);
        }
        FromRenderer::ContextMenu(params) => input_events::context_menu(context, contents, params),
        FromRenderer::Console {
            level,
            message,
            line,
            source,
        } => {
            api::console_message::console_message(
                context,
                contents,
                level,
                message,
                (line, source),
            );
        }
        FromRenderer::Gone { reason } => {
            crate::log::stderr!("electron: the page of webContents {contents} is gone: {reason:?}");
            protocol_serve::cancel_all(context, contents);
            page_events::render_process_gone(context, contents, &reason);
        }
        FromRenderer::FoundInPage {
            request_id,
            active_match_ordinal,
            matches,
            final_update,
        } => {
            let found = api::contents_stubs::found_result(
                context,
                contents,
                request_id,
                active_match_ordinal,
                matches,
                final_update,
            );
            api::define::report(context, found);
        }
        _ => {}
    }
}

/// What the page's document asked of the app: a title, an address, a window, a download, files,
/// or the clipboard, which the shell owns (P24).
fn page_request(
    context: &mut boa_engine::Context,
    contents: ContentsId,
    request: verve_dom::Request,
) {
    use verve_dom::Request;
    match request {
        // The window is titled by its page, as in Electron, unless a listener of the window's
        // 'page-title-updated' says otherwise.
        Request::Title(title) => {
            page_events::page_event(context, contents, PageEvent::TitleUpdated(title));
        }
        Request::ChooseFiles(request) => api::dialog::page_files(context, contents, &request),
        Request::WriteClipboard { text, html, custom } => {
            let hub = &api::shared(context).hub;
            hub.to_shell(ToShell::WriteClipboard { text, html, custom });
        }
        Request::ReadClipboard { call } => {
            let hub = &api::shared(context).hub;
            hub.to_shell(ToShell::ReadClipboard { contents, call });
        }
        _ => {}
    }
}

/// What `contents` asks to go to, open or save, from the page `source` names.
#[inline(never)]
fn page_goes(
    context: &mut boa_engine::Context,
    contents: ContentsId,
    request: verve_dom::Request,
    source: RequestSource,
) {
    use verve_dom::Request;
    let mut options = LoadOptions {
        source: Some(source),
        ..Default::default()
    };
    match request {
        // A page that goes to another address (`location.href`, a link, a form) asks the
        // main process, whose `will-navigate` listeners may refuse.
        Request::Navigate { url, replace } => {
            navigation::page_navigates(context, contents, (url, options), replace);
        }
        Request::Open {
            url,
            name,
            features,
        }
        | Request::OpenLinked {
            url,
            name,
            features,
            ..
        } => window_open::requested(context, contents, (url, name, features), options),
        Request::Submit { url, window, body } => {
            options.body = Some(body);
            match window {
                None => navigation::page_navigates(context, contents, (url, options), false),
                Some(name) => {
                    let opened = (url, name, String::new());
                    window_open::requested(context, contents, opened, options);
                }
            }
        }
        Request::Download {
            url,
            filename,
            disposition,
            blob,
        } => {
            let answer = blob.map(|(bytes, mime)| api::download::Answer {
                mime,
                disposition: disposition.unwrap_or_default(),
                bytes,
            });
            let referrer = options.source.and_then(|source| source.referrer);
            let request = (url, filename, referrer, answer);
            api::download_item::from_page(context, contents, request);
        }
        _ => {}
    }
}

/// How often the pages are asked whether they still answer; one that has been busy for
/// [`page_events::UNRESPONSIVE_AFTER`] is `'unresponsive'`.
const HEARTBEAT: Duration = Duration::from_secs(1);

/// The `code` of a thrown error, as `err.code` reads it.
fn error_code(context: &mut boa_engine::Context, error: &boa_engine::JsError) -> Option<String> {
    let value = error.clone().into_opaque(context).ok()?;
    let code = native::get(&value, "code", context).ok()?;
    code.as_string().map(|code| code.to_std_string_escaped())
}

/// Makes the realm's `process` the browser process's, and its console the app's own.
///
/// `process.exit` is `app.exit` (see [`api::process::install`]). Console lines go where Electron's main
/// process writes them: standard output, and standard error for warnings and errors. An error
/// nobody caught is told to the shell for its error box, and the app goes on until it quits.
fn set_up_process(runtime: &mut Runtime, hub: &Arc<Hub>) {
    let launch = hub.launch();
    let error_hub = Arc::clone(hub);
    let default = ProcessInfo::default();
    let mut argv = vec![default.exec_path.clone()];
    argv.extend(launch.argv.iter().cloned());
    let info = ProcessInfo {
        // Electron's main process reports Node's own title, whatever the app is called.
        title: "node".into(),
        process_type: Some("browser".into()),
        argv,
        argv0: std::env::args_os()
            .next()
            .map_or(default.argv0.clone(), |arg| {
                arg.to_string_lossy().into_owned()
            }),
        resources_path: Some(launch.resources_path.to_string_lossy().into_owned()),
        default_app: !matches!(launch.target, Target::Packaged { .. }),
        on_uncaught: UncaughtBehavior::Report(Arc::new(move |line| {
            error_hub.error_box(
                "A JavaScript error occurred in the main process".into(),
                format!("Uncaught Exception:\n{line}"),
            );
        })),
        ..default
    };
    if let Err(error) = runtime.set_process_info(info) {
        crate::log::stderr!("electron: process could not be set up: {error}");
    }
    let log = Arc::downgrade(hub);
    runtime.set_console_sink(Some(Box::new(move |level, text, _| {
        if let Some(hub) = log.upgrade() {
            hub.log_console(None, text);
        }
        match level {
            Level::Warn | Level::Error => crate::log::stderr!("{text}"),
            _ => crate::log::stdout!("{text}"),
        }
    })));
}

impl Guest for MainGuest {
    type View = ();
    type Event = ();

    fn tick(&mut self) {
        self.hub.count_beat();
        beat::run(&mut self.runtime);
        if self.sweep_at.is_some() {
            self.sweep_at = api::ipc_main::sweep(self.runtime.context());
        }
        let beat = self.take_beat();
        let closed = window_lifecycle::close_overdue(self.runtime.context());
        let pumped = api::message_port_main::pump(self.runtime.context());
        let utility = api::utility_process::pump(self.runtime.context());
        if beat || closed || pumped || utility {
            self.runtime.run_microtasks();
        }
        // Last, so that what timers and their microtasks changed goes out in this turn.
        menu_state::sync(self.runtime.context());
        if let Some(code) = self.failed {
            self.hub.shutdown(code);
        }
        self.maybe_idle_sweep();
    }

    fn next_due(&self) -> Option<Duration> {
        let sweep = self
            .sweep_at
            .map(|at| at.saturating_duration_since(Instant::now()));
        let closing = self
            .api
            .windows
            .next_overdue()
            .map(|at| at.saturating_duration_since(Instant::now()));
        let pages = self
            .api
            .windows
            .any_live()
            .then(|| self.beat_at.saturating_duration_since(Instant::now()));
        let idle_sweep = self.idle.delay(false);
        [
            beat::next_due(&self.runtime),
            sweep,
            closing,
            pages,
            idle_sweep,
        ]
        .into_iter()
        .flatten()
        .min()
    }

    fn drain(&mut self, _out: &mut Outbox<()>) {
        self.say_memory();
    }

    fn publish(&mut self, _applied: u64, _ran: bool) -> Option<()> {
        None
    }

    fn interrupt_handle(&mut self) -> Option<InterruptHandle> {
        Some(self.runtime.interrupt_handle())
    }

    fn shutdown(&mut self) {
        api::utility_process::shutdown(self.runtime.context());
        self.runtime.flush_code_cache();
        crate::trace::code_cache(format_args!("main"), self.runtime.code_cache_stats());
    }
}
