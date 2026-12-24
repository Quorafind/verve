//! `verve-browser [url ...]`: standalone multi-tab web browser powered by Verve + GPUI, with
//! zero Electron dependencies.
//!
//! Also supports `verve-browser --check <url> [--screenshot <path>] [--timeout <secs>]` for
//! headless smoke verification and software-rasterised screenshots of live websites.

#![cfg_attr(windows, windows_subsystem = "windows")]

use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui::{
    App, AppContext as _, Bounds, QuitMode, TitlebarOptions, WindowBounds, WindowOptions, px, size,
};
use verve_browser::app::BrowserWindow;
use verve_browser::cookies::BrowserCookies;
use verve_browser::page_guest::{TabInit, TabSession};
use verve_browser::url_bar::{START_URL, normalize_input};
use verve_layout::HeadlessMeasurer;
use verve_webview::GpuiMeasurer;

#[cfg(all(
    not(feature = "alloc-trace"),
    any(target_os = "windows", target_os = "macos")
))]
#[global_allocator]
static ALLOCATOR: mimalloc_safe::MiMalloc = mimalloc_safe::MiMalloc;

#[cfg(all(
    feature = "alloc-trace",
    any(target_os = "windows", target_os = "macos")
))]
#[global_allocator]
static ALLOCATOR: verve_browser::alloc_trace::TracingMiMalloc =
    verve_browser::alloc_trace::TracingMiMalloc;

#[cfg(any(target_os = "windows", target_os = "macos"))]
fn init_allocator() {
    // Values from `mimalloc.h`'s `enum mi_option_e`.
    const MI_OPTION_EAGER_COMMIT: std::ffi::c_int = 3;
    const MI_OPTION_ABANDONED_PAGE_PURGE: std::ffi::c_int = 12;
    const MI_OPTION_PURGE_DELAY: std::ffi::c_int = 15;
    const MI_OPTION_ARENA_PURGE_MULT: std::ffi::c_int = 24;
    const MI_OPTION_PURGE_EXTEND_DELAY: std::ffi::c_int = 25;

    unsafe extern "C" {
        fn mi_option_set_default(option: std::ffi::c_int, value: std::ffi::c_long);
        fn mi_collect(force: bool);
    }

    fn purge() {
        // SAFETY: `MiMalloc` is the active global allocator and `mi_collect` is thread-safe.
        unsafe {
            mi_collect(true);
        }
    }

    // SAFETY: Configures mimalloc defaults before worker threads start while keeping explicit
    // `MIMALLOC_*` environment overrides working.
    unsafe {
        mi_option_set_default(MI_OPTION_EAGER_COMMIT, 0);
        mi_option_set_default(MI_OPTION_ABANDONED_PAGE_PURGE, 1);
        // Keep purge delay short (10 ms) and disable extending the delay on new frees so active
        // 60 fps video/canvas pages do not starve purging and retain hundreds of megabytes of
        // already-freed segments.
        mi_option_set_default(MI_OPTION_PURGE_DELAY, 10);
        mi_option_set_default(MI_OPTION_ARENA_PURGE_MULT, 1);
        mi_option_set_default(MI_OPTION_PURGE_EXTEND_DELAY, 0);
    }
    verve_page::allocator::register_purge(purge);
    verve::boa_engine::heap::register_thread_purge(purge);
}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
fn init_allocator() {
    fn purge() {
        unsafe extern "C" {
            fn malloc_trim(pad: usize) -> std::ffi::c_int;
        }
        // SAFETY: `malloc_trim(0)` is a thread-safe glibc call returning free pages to the OS.
        unsafe {
            let _ = malloc_trim(0);
        }
    }
    verve_page::allocator::register_purge(purge);
    verve::boa_engine::heap::register_thread_purge(purge);
}

#[cfg(not(any(
    target_os = "windows",
    target_os = "macos",
    all(target_os = "linux", target_env = "gnu")
)))]
fn init_allocator() {}

enum Mode {
    Version,
    Help,
    Gui {
        urls: Vec<String>,
        jitless: bool,
        console: bool,
        control_file: Option<PathBuf>,
        enable_control: bool,
    },
    Check {
        url: String,
        screenshot: Option<PathBuf>,
        timeout: Duration,
        jitless: bool,
        console: bool,
    },
}

const USAGE: &str =
    "usage: verve-browser [--console] [--control] [--control-file <path>] [--jitless] [url ...]
       verve-browser --check <url> [--screenshot <path>] [--timeout <secs>] [--console] [--jitless]
       verve-browser --version";

fn parse_args() -> Mode {
    let mut args = std::env::args().skip(1);
    let mut urls = Vec::new();
    let mut check_url: Option<String> = None;
    let mut screenshot: Option<PathBuf> = None;
    let mut timeout = Duration::from_secs(15);
    let mut jitless = false;
    let mut console = false;
    let mut enable_control = false;
    let mut control_file: Option<PathBuf> = None;

    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--version" | "-V" | "-v" => return Mode::Version,
            "--help" | "-h" => return Mode::Help,
            "--jitless" => jitless = true,
            "--console" => console = true,
            "--control" => enable_control = true,
            "--control-file" => {
                enable_control = true;
                control_file = args.next().map(PathBuf::from);
            }
            "--check" => {
                check_url = args.next();
            }
            "--screenshot" => {
                screenshot = args.next().map(PathBuf::from);
            }
            "--timeout" => {
                if let Some(val) = args.next()
                    && let Ok(secs) = val.parse::<u64>()
                {
                    timeout = Duration::from_secs(secs.max(1));
                }
            }
            other => urls.push(normalize_input(other)),
        }
    }

    if let Some(url) = check_url {
        Mode::Check {
            url: normalize_input(&url),
            screenshot,
            timeout,
            jitless,
            console,
        }
    } else {
        Mode::Gui {
            urls,
            jitless,
            console,
            control_file,
            enable_control,
        }
    }
}

fn disable_jit_for_process() {
    // SAFETY: Called in `main` before any isolate, worker, or GPUI thread is spawned.
    unsafe {
        std::env::set_var("VERVE_JIT", "0");
    }
}

fn run_headless_check(url: String, screenshot: Option<PathBuf>, timeout: Duration) -> ExitCode {
    let start = Instant::now();
    verve_browser::net::prewarm(std::slice::from_ref(&url));
    let mut tab = TabSession::new(TabInit {
        id: 1,
        url: url.clone(),
        viewport: (1280., 800., 1.),
        dark: false,
        visible: true,
        measurer: Arc::new(HeadlessMeasurer),
        cookies: BrowserCookies::new(),
        remote_fonts: false,
        wake: Arc::new(|| {}),
    });

    let mut latest_list = None;
    let mut latest_images = Arc::new(verve_layout::ImageTable::default());
    let mut latest_videos = Arc::new(verve_page::VideoFrameTable::default());
    let mut settled_at: Option<Instant> = None;
    while start.elapsed() < timeout {
        let (view, _actions) = tab.poll();
        if let Some(v) = view {
            if let Some(list) = v.display_list {
                latest_list = Some(list);
            }
            latest_images = v.images;
            if !tab.has_live_videos() {
                latest_videos = v.videos;
            }
        }
        if let Some(videos) = tab.poll_live_videos() {
            latest_videos = videos;
        }
        if !tab.is_loading() && latest_list.is_some() {
            let since = *settled_at.get_or_insert_with(Instant::now);
            if since.elapsed() >= Duration::from_millis(350) {
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(15));
    }

    let elapsed_ms = start.elapsed().as_millis();
    let items = latest_list.as_ref().map_or(0, |l| l.items.len());
    let sandbox = tab
        .eval_blocking(
            "String(typeof process === 'undefined' && typeof require === 'undefined' && typeof Buffer === 'undefined')".into(),
            Duration::from_secs(2),
        )
        .unwrap_or_else(|e| format!("err:{e}"));

    println!(
        "url={} final_url={} title={:?} elapsed_ms={} paint_items={} sandbox_clean={}",
        url,
        tab.url(),
        tab.title(),
        elapsed_ms,
        items,
        sandbox
    );
    tab.flush_and_trace_blocking(Duration::from_secs(2));
    verve::js_profile::flush();

    if let (Some(path), Some(list)) = (screenshot, latest_list)
        && let Err(err) = verve_webview::screenshot::write_with_videos(
            &path,
            &list,
            &latest_images,
            &latest_videos,
            (1280, 800),
            Some([1., 1., 1., 1.]),
        )
    {
        eprintln!("verve-browser: screenshot failed: {err}");
        return ExitCode::FAILURE;
    }

    if items > 0 && !tab.is_loading() {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

fn run_gui(initial_urls: Vec<String>) -> ExitCode {
    let urls = if initial_urls.is_empty() {
        vec![START_URL.to_owned()]
    } else {
        initial_urls
    };
    // Overlap network service/TLS root-cert/preconnect, GPUI GPU warm-up, and Bushtit realm
    // snapshot prewarm in parallel before the window opens. WebGL initializes lazily on first
    // WebGL context so non-WebGL pages (such as video playback) avoid DX12 adapter overhead.
    verve_browser::net::prewarm(&urls);
    verve_webview::prewarm_gpu();
    let _ = std::thread::Builder::new()
        .name("realm-prewarm".into())
        .spawn(|| {
            let _ = verve::warm_realm_snapshot();
        });
    let application = gpui_platform::application().with_quit_mode(QuitMode::LastWindowClosed);
    application.run(move |cx: &mut App| {
        verve_webview::finish_gpu_prewarm();
        let measurer = Arc::new(GpuiMeasurer::new(Arc::clone(cx.text_system())));
        let cookies = BrowserCookies::new();
        let (wake_tx, wake_rx) = async_channel::bounded::<()>(1);
        let bounds = Bounds::centered(None, size(px(1280.), px(820.)), cx);
        let focus = !std::env::var_os("VERVE_NO_FOCUS").is_some_and(|v| !v.is_empty() && v != "0");
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(bounds)),
            titlebar: Some(TitlebarOptions {
                title: Some("Verve Browser".into()),
                appears_transparent: true,
                ..TitlebarOptions::default()
            }),
            window_decorations: cfg!(target_os = "linux")
                .then_some(gpui::WindowDecorations::Client),
            window_min_size: Some(size(px(900.), px(560.))),
            focus,
            show: true,
            inactive_frame_interval: None,
            ..WindowOptions::default()
        };
        let open_task = cx.open_window(options, |window, cx| {
            cx.new(|cx| BrowserWindow::new(urls, measurer, cookies, wake_tx, window, cx))
        });
        cx.spawn(async move |cx| {
            let Ok(handle) = open_task.await else {
                cx.update(|cx| cx.quit());
                return;
            };
            let mut cx = cx.clone();
            while wake_rx.recv().await.is_ok() {
                let ok = handle.update(&mut cx, |view, window, cx| {
                    view.pump(window, cx);
                });
                if ok.is_err() {
                    break;
                }
            }
        })
        .detach();
    });
    #[cfg(any(target_os = "windows", target_os = "macos"))]
    if std::env::var_os("VERVE_MEM_DUMP").is_some_and(|v| !v.is_empty() && v != "0") {
        #[cfg(feature = "alloc-trace")]
        verve_browser::alloc_trace::dump_summary();
        unsafe extern "C" {
            fn mi_stats_print(out: *mut std::ffi::c_void);
        }
        // SAFETY: `mi_stats_print(NULL)` is mimalloc's thread-safe stderr stats dump.
        unsafe {
            mi_stats_print(std::ptr::null_mut());
        }
    }
    ExitCode::SUCCESS
}

#[cfg(windows)]
fn attach_parent_console() {
    const ATTACH_PARENT_PROCESS: u32 = u32::MAX;
    const STD_OUTPUT_HANDLE: u32 = (-11i32) as u32;
    const STD_ERROR_HANDLE: u32 = (-12i32) as u32;
    const FILE_TYPE_UNKNOWN: u32 = 0;
    const INVALID_HANDLE_VALUE: isize = -1;
    unsafe extern "system" {
        fn AttachConsole(dw_process_id: u32) -> i32;
        fn GetStdHandle(n_std_handle: u32) -> isize;
        fn GetFileType(h_file: isize) -> u32;
    }
    // SAFETY: Standard Win32 handle queries; only attach to the parent console when neither stdout
    // nor stderr is already redirected to a valid pipe/file handle.
    unsafe {
        let valid =
            |h: isize| h != 0 && h != INVALID_HANDLE_VALUE && GetFileType(h) != FILE_TYPE_UNKNOWN;
        if valid(GetStdHandle(STD_OUTPUT_HANDLE)) || valid(GetStdHandle(STD_ERROR_HANDLE)) {
            return;
        }
        let _ = AttachConsole(ATTACH_PARENT_PROCESS);
    }
}

#[cfg(not(windows))]
fn attach_parent_console() {}

fn main() -> ExitCode {
    init_allocator();
    if std::env::var_os("VERVE_TRACE_STARTUP").is_some_and(|v| !v.is_empty() && v != "0") {
        verve::timing::enable(|_| {});
    }
    match parse_args() {
        Mode::Version => {
            attach_parent_console();
            println!("verve-browser {}", env!("CARGO_PKG_VERSION"));
            ExitCode::SUCCESS
        }
        Mode::Help => {
            attach_parent_console();
            println!("{USAGE}");
            ExitCode::SUCCESS
        }
        Mode::Check {
            url,
            screenshot,
            timeout,
            jitless,
            console,
        } => {
            if jitless {
                disable_jit_for_process();
            }
            let _ = init_console_diag(console, None);
            attach_parent_console();
            run_headless_check(url, screenshot, timeout)
        }
        Mode::Gui {
            urls,
            jitless,
            console,
            control_file,
            enable_control,
        } => {
            if jitless {
                disable_jit_for_process();
            }
            let ctl = if enable_control || console {
                let path =
                    control_file.or_else(|| Some(verve_browser::ctl::default_control_path()));
                verve_browser::ctl::init(path)
            } else {
                verve_browser::ctl::init(None)
            };
            let _ = init_console_diag(console, ctl.as_deref());
            let code = run_gui(urls);
            verve_browser::ctl::cleanup();
            code
        }
    }
}

fn init_console_diag(spawn_helper: bool, ctl_path: Option<&std::path::Path>) -> Option<PathBuf> {
    if spawn_helper {
        let log = verve_browser::diag::init(Some(verve_browser::diag::default_log_path()))?;
        let _ = verve_browser::diag::spawn_console_helper(&log, ctl_path);
        Some(log)
    } else {
        verve_browser::diag::init(None)
    }
}
