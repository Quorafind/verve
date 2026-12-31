//! The shell: the OS's thread, the app's windows, and the wake that tells it there is news.
//!
//! The Hub is what the app's JavaScript threads use; this side owns none of them. A message
//! lands in a queue from whichever thread asked for it, the queue's owner is woken through a
//! channel of its own, and the OS thread turns what it finds into GPUI windows: so a script
//! that never returns holds its own thread and nothing else.
//!
//! The windows are [`window`]'s (one per `BrowserWindow`: frame, limits, drag areas, owner and
//! modal windows, what they report), the system's part of them [`platform`]'s, and
//! [`shell`] only says which window a message is for. What a window draws is the display list
//! `verve-layout` makes on the page's own thread ([`DomElement`](dom_element)), and the
//! [`AppRegion`]s the window is dragged by are the list's own hitboxes.

mod capture;
#[cfg(feature = "browser-components")]
mod components;
mod dialog;
mod drag_areas;
mod frame_timer;
pub(crate) mod inspector;
mod menu;
mod native;
mod platform;
mod report;
mod shell;
mod shortcut;
mod tray;
mod window;

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use gpui::{App, QuitMode};
use verve_electron::Hub;
use verve_electron::hub::{Program, ShellPort};
use verve_electron::ids::WindowId;
use verve_electron::msg::{AppEvent, ToShell};

pub use verve_webview::{AppRegion, GpuiMeasurer, drag_area, keymap, prewarm_gpu, screenshot};

use crate::capture::Capture;
use crate::shell::{Inbox, Item, Shell};

struct ElectronMemorySink(verve_electron::memtrace::Source);

impl verve_webview::hooks::MemorySink for ElectronMemorySink {
    fn due(&self) -> bool {
        self.0.due()
    }

    fn set(&self, fields: Vec<(&'static str, u64)>) {
        self.0.set(fields);
    }
}

fn install_webview_hooks() {
    use verve_webview::hooks::{Hooks, MemorySink, TextTrace};
    verve_webview::hooks::install(Hooks {
        on_paint: || {
            verve_electron::memtrace::PAINTS.fetch_add(1, Ordering::Relaxed);
        },
        on_text_trace: |point| {
            use verve_electron::trace::Point;
            let mapped = match point {
                TextTrace::FirstResolve => Point::FirstResolve,
                TextTrace::ResolveDone => Point::ResolveDone,
                TextTrace::MetricsDone => Point::MetricsDone,
                TextTrace::ShapeStart => Point::ShapeStart,
                TextTrace::FirstShaped => Point::FirstShaped,
                TextTrace::LayoutFinished => Point::LayoutFinished,
            };
            verve_electron::trace::mark(mapped);
        },
        log_stderr: |args| verve_electron::log::stderr_line(args),
        memory_enabled: verve_electron::memtrace::enabled,
        make_memory_source: |name| {
            verve_electron::memtrace::source(name)
                .map(|source| Box::new(ElectronMemorySink(source)) as Box<dyn MemorySink>)
        },
    });
}

/// What an embedder can do to the shell besides what the Hub sends it.
#[derive(Clone)]
pub struct Control(Inbox);

impl Control {
    /// The page of `window` has these `-webkit-app-region` boxes now.
    pub fn set_app_regions(&self, window: WindowId, regions: Vec<AppRegion>) {
        self.0.push_item(Item::Regions(window, regions));
    }
}

/// Runs an app: the OS thread's GPUI application, the windows the main process asks it for, and
/// the app's script, which runs once the shell is listening (its isolate is made while GPUI starts). Answers the code the process
/// leaves with.
pub fn run(hub: Arc<Hub>, program: Program) -> i32 {
    run_early(hub, program, None)
}

/// [`run`] that takes a picture of the first window's page once it stops changing, writes it to
/// `path` as a PNG and ends: `electron --screenshot <path>`. It leaves with 1 when no picture could
/// be made, whatever the app's exit code is.
pub fn run_screenshot(hub: Arc<Hub>, program: Program, path: PathBuf) -> i32 {
    run_early(hub, program, Some(path))
}

/// [`run`] and [`run_screenshot`]: the main isolate is made as soon as the shell can be written to,
/// so its runtime is built while GPUI starts, and the app's script runs, and `ready` follows, when
/// the shell is listening: no code of the app runs before.
fn run_early(hub: Arc<Hub>, program: Program, screenshot: Option<PathBuf>) -> i32 {
    run_inner(
        hub,
        |hub, _| hub.announce_ready(),
        screenshot,
        Some(program),
    )
}

/// [`run`] with `start` in place of the app's script: it is called once, on the OS thread, when
/// the shell is listening, and may start threads that talk to the Hub.
pub fn run_with(hub: Arc<Hub>, start: impl FnOnce(&Arc<Hub>, Control) + 'static) -> i32 {
    run_inner(hub, start, None, None)
}

fn connect_shell(hub: &Arc<Hub>, inbox: &Inbox) {
    // The system's own error box when no window exists, the user's clipboard and trash, unless the
    // environment says no (the tests of this crate do, so none reaches the desktop).
    if native::touches_desktop() {
        hub.allow_desktop();
        verve_webview::clipboard::use_system();
    }
    // The inspector is a window of the shell's: `openDevTools()` writes no element tree or console
    // to the terminal (`inspectElement` still writes its one line).
    hub.show_inspector_in_window();
    hub.set_shell(Arc::new(Port {
        inbox: inbox.clone(),
        hub: Arc::downgrade(hub),
    }));
}

fn run_inner(
    hub: Arc<Hub>,
    start: impl FnOnce(&Arc<Hub>, Control) + 'static,
    screenshot: Option<PathBuf>,
    early: Option<Program>,
) -> i32 {
    install_webview_hooks();
    let failed = Arc::new(AtomicBool::new(false));
    let capture_failed = Arc::clone(&failed);
    let (wake, woken) = async_channel::bounded(1);
    let inbox = Inbox::new(wake);
    connect_shell(&hub, &inbox);
    if let Some(program) = early {
        hub.start_isolate(program);
    }
    let app = Arc::clone(&hub);
    // The app ends when the main process says so (`ToShell::Quit`, or the Hub's exit code), never
    // because the last window closed: GPUI's default quits then on Windows and Linux, and that
    // would end an app whose `'closed'` listener is about to open another window, with code 0.
    let application = gpui_platform::application().with_quit_mode(QuitMode::Explicit);
    verve_electron::trace::mark(verve_electron::trace::Point::ShellPlatform);
    let reopened = Arc::clone(&hub);
    application.on_reopen(move |cx| {
        let has_visible_windows = !cx.windows().is_empty();
        let event = AppEvent::Activate {
            has_visible_windows,
        };
        reopened.from_shell(verve_electron::msg::FromShell::App(event));
    });
    let opened = Arc::clone(&hub);
    application.on_open_urls(move |urls| {
        for url in urls {
            let event = match file_of(&url) {
                Some(path) => AppEvent::OpenFile(path),
                None => AppEvent::OpenUrl(url),
            };
            opened.from_shell(verve_electron::msg::FromShell::App(event));
        }
    });
    #[cfg(target_os = "macos")]
    let quit_failed = {
        verve_electron::use_macos_windows(platform::macos::window_frame());
        let asked = Arc::clone(&hub);
        platform::macos::ask_before_quitting(move || {
            asked.from_shell(verve_electron::msg::FromShell::App(AppEvent::QuitRequested));
        });
        Arc::clone(&failed)
    };
    application.run(move |cx: &mut App| {
        verve_electron::trace::mark(verve_electron::trace::Point::ShellRunning);
        #[cfg(target_os = "macos")]
        leave_with_the_apps_code(&app, quit_failed, cx);
        verve_electron::memtrace::count_thread_messages();
        verve_webview::finish_gpu_prewarm();
        if app.exit_code().is_some() {
            platform::quit(cx);
            return;
        }
        // Pages are laid out with GPUI's own text system, whose font ids the windows draw with.
        let measurer = Arc::new(GpuiMeasurer::new(Arc::clone(cx.text_system())));
        let counted = Arc::clone(&measurer);
        verve_electron::memtrace::probe("shell_text", move || counted.memory());
        app.set_text_measurer(measurer);
        let mut shell = Shell::new(Arc::clone(&app), inbox.clone());
        if let Some(path) = screenshot {
            shell.capture(Capture::new(path, capture_failed));
            // Nothing wakes the shell when a page has been still for long enough.
            wake_every(&inbox, Duration::from_millis(150), cx);
        }
        cx.spawn(async move |cx| {
            let mut cx = cx.clone();
            while woken.recv().await.is_ok() {
                shell.process(&mut cx).await;
            }
        })
        .detach();
        let displays = inbox.clone();
        cx.observe_displays(move |_, _| displays.push_item(Item::Displays))
            .detach();
        quit_through_the_main_process(&app, cx);
        // Report displays synchronously before `announce_ready` so `screen` is populated before
        // `app.whenReady()` fires even when the entry script already finished during shell boot.
        app.from_shell(verve_electron::msg::FromShell::Displays(
            platform::displays(cx),
        ));
        verve_electron::trace::mark(verve_electron::trace::Point::ShellReady);
        start(&app, Control(inbox));
    });
    // A picture that could not be made is a failure, whatever the app's own code says.
    if failed.load(Ordering::SeqCst) {
        return 1;
    }
    hub.exit_code().unwrap_or(0)
}

/// Ends the process with the app's code, whole, after writing what the run recorded.
pub fn finish(code: i32) -> ! {
    use std::io::Write as _;
    verve_electron::trace::report();
    // The isolates are not dropped: their JavaScript profiles are written now.
    verve::js_profile::flush();
    verve_layout::trace::finish();
    // A flush that fails has nowhere left to say so.
    let _ = (std::io::stdout().flush(), std::io::stderr().flush());
    std::process::exit(code)
}

/// AppKit ends the process itself, with 0, after the quit observers: [`run`] never returns on
/// macOS, so the app's own code is given here.
#[cfg(target_os = "macos")]
fn leave_with_the_apps_code(hub: &Arc<Hub>, failed: Arc<AtomicBool>, cx: &mut App) {
    let hub = Arc::clone(hub);
    cx.on_app_quit(move |_| {
        if platform::macos::leaving() {
            let failed = failed.load(Ordering::SeqCst);
            finish(if failed {
                1
            } else {
                hub.exit_code().unwrap_or(0)
            });
        }
        std::future::ready(())
    })
    .detach();
}

/// Wakes the shell every `period`, for what it waits for without anything telling it.
fn wake_every(inbox: &Inbox, period: Duration, cx: &mut App) {
    let waker = inbox.clone();
    cx.spawn(async move |cx| {
        loop {
            cx.background_executor().timer(period).await;
            waker.wake();
        }
    })
    .detach();
}

/// A system that asks the app to quit (a shutdown, a Cmd+Q the menu did not take) is told to the
/// main process as `app.quit()`, which asks the windows and says `will-quit`.
///
/// GPUI calls this observer, then drops every window, then waits `SHUTDOWN_TIMEOUT` (200 ms) for
/// the futures it returned without ever polling this shell's pump, and on Windows leaves with
/// code 0 after `WM_ENDSESSION`. So the message is sent at once and nothing waits. GPUI's
/// `WindowsWindow::drop` only hides a window and leaves its destruction to a task that never
/// runs, so no window says `Closed` on this path either: the main process hears of the quit and
/// of nothing after it, and what it would do in answer (a `before-quit` veto, an exit code) is
/// lost. Catching `WM_QUERYENDSESSION` before GPUI shuts down is the way to more, and is not done.
fn quit_through_the_main_process(hub: &Arc<Hub>, cx: &mut App) {
    let hub = Arc::clone(hub);
    cx.on_app_quit(move |_| {
        if hub.exit_code().is_none() {
            hub.from_shell(verve_electron::msg::FromShell::App(AppEvent::QuitRequested));
        }
        std::future::ready(())
    })
    .detach();
}

/// The path a `file://` URL names, or `None` for any other address (and for a host that is not
/// this machine, off Windows, where it is a UNC share).
fn file_of(url: &str) -> Option<std::path::PathBuf> {
    let rest = url.strip_prefix("file://")?;
    let (host, path) = rest.split_at(rest.find('/')?);
    let path = String::from_utf8(verve::encoding::percent_decode(path)).ok()?;
    match host {
        "" | "localhost" => {
            // A drive letter's path begins `/C:/`: the slash is the URL's.
            let drive = path.as_bytes().get(2) == Some(&b':') && cfg!(windows);
            Some(
                path.strip_prefix('/')
                    .filter(|_| drive)
                    .unwrap_or(&path)
                    .into(),
            )
        }
        _ if cfg!(windows) => Some(format!("//{host}{path}").into()),
        _ => None,
    }
}

/// The Hub's end of the shell: messages land in the shell's queue from whichever thread sent
/// them, and the OS thread is woken to take them.
struct Port {
    inbox: Inbox,
    hub: std::sync::Weak<Hub>,
}

impl ShellPort for Port {
    fn supports_browser_components(&self) -> bool {
        cfg!(feature = "browser-components")
    }

    fn send(&self, msg: ToShell) {
        self.inbox.queue(msg);
    }

    fn wake(&self) {
        self.inbox.wake();
    }

    fn capture_page_async(
        &self,
        contents: verve_electron::ids::ContentsId,
        rect: Option<verve_electron::hub::CaptureRect>,
        reply: verve_electron::hub::CaptureReply,
    ) -> Result<(), verve_electron::hub::CaptureReply> {
        if let Some(hub) = self.hub.upgrade() {
            self.inbox
                .capture(contents, hub.page_generation(contents), rect, reply);
        }
        Ok(())
    }

    fn capture_page(
        &self,
        contents: verve_electron::ids::ContentsId,
        rect: Option<verve_electron::hub::CaptureRect>,
    ) -> Option<verve_electron::NativeImage> {
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        self.inbox.push_item(Item::CapturePage {
            contents,
            rect,
            reply: tx,
        });
        rx.recv_timeout(Duration::from_secs(5)).ok().flatten()
    }
}

#[cfg(test)]
mod tests {
    use super::file_of;

    #[test]
    fn browser_components_follow_the_gpui_host_feature() {
        std::thread::Builder::new()
            .stack_size(64 << 20)
            .spawn(|| {
                verve::set_thread_stack(64 << 20);
                let hub = super::Hub::new(verve_electron::ElectronOptions {
                    app_path: ".".into(),
                    dark: false,
                });
                let (wake, _woken) = async_channel::bounded(1);
                hub.set_shell(std::sync::Arc::new(super::Port {
                    inbox: super::Inbox::new(wake),
                    hub: std::sync::Arc::downgrade(&hub),
                }));
                let mut runtime = verve::Runtime::new();
                verve_electron::api::install(&mut runtime, hub);
                let electron = runtime.require("electron").expect("electron");
                verve::native::define_global(runtime.context(), "electron", electron)
                    .expect("global electron");
                // 用后续选项中断构造，避免为能力检测启动页面线程。
                let result = runtime.eval(
                    r#"(() => {
                        const {BrowserWindow} = electron;
                        let reads = 0;
                        const stop = {};
                        try {
                            new BrowserWindow({
                                get browserComponents() { reads++; return true; },
                                get webPreferences() { throw stop; }
                            });
                        } catch (err) {
                            if (err !== stop) throw err;
                        }
                        const methods = ['getBrowserComponents', 'setBrowserComponents',
                            'setBrowserComponentVisible', 'setBrowserControlVisible',
                            'setBrowserCustomizing', 'setBrowserTabs'];
                        return JSON.stringify([reads, ...new Set(methods.map(k => typeof BrowserWindow.prototype[k]))]);
                    })()"#,
                );
                let expected = if cfg!(feature = "browser-components") {
                    r#"[1,"function"]"#
                } else {
                    r#"[0,"undefined"]"#
                };
                assert_eq!(verve::print(&result.expect("BrowserWindow API")), expected);
            })
            .expect("test thread")
            .join()
            .expect("host feature check");
    }

    #[test]
    fn a_file_url_names_its_decoded_path_and_other_urls_name_none() {
        let path = file_of("file:///tmp/a%20b.txt").expect("a path");
        assert!(path.ends_with("a b.txt"));
        assert!(file_of("https://example.com/").is_none());
        let share = file_of("file://server/share/x");
        assert_eq!(share.is_some(), cfg!(windows));
        assert!(share.is_none_or(|path| path.to_string_lossy().ends_with("share/x")));
    }
}
