//! `electron [--headless] [options] [app-directory | file.js | url]`: the command line of Electron
//! 39. `--headless` runs the app on a shell with no display that prints what the windows do.
//!
//! What the arguments mean is `verve_electron::launcher`'s; this decides what to do with it: print
//! a version, run as Node (`ELECTRON_RUN_AS_NODE`) before any window system is touched, or start
//! the app's processes in this one.

// A Windows GUI program, as Electron's `electron.exe` is, so that starting it does not open a console
// window; what it has to say to a terminal reaches it through `attach_parent_console`, which `main`
// calls first unless `ELECTRON_NO_ATTACH_CONSOLE` is set, as Electron's does.
#![cfg_attr(windows, windows_subsystem = "windows")]

use std::ffi::OsString;
use std::io::Write as _;
use std::process::ExitCode;

use verve_electron::fuses::Fuses;
use verve_electron::launcher::{self, Env, Launch, USAGE};
use verve_electron::log::{attach_parent_console, redirect_stderr};

#[cfg(feature = "alloc-trace")]
#[global_allocator]
static ALLOCATOR: verve_electron::alloc_trace::Counting = verve_electron::alloc_trace::Counting;

#[cfg(all(
    any(target_os = "macos", all(windows, not(feature = "renderer-process"))),
    not(feature = "alloc-trace")
))]
#[global_allocator]
static ALLOCATOR: mimalloc_safe::MiMalloc = mimalloc_safe::MiMalloc;

// 独立文档各有自己的堆。复用 Browser 的系统堆和空闲回收钩子，
// 避免每个短生命周期的进程都为多条线程重复提交分配器的尺寸分类页。
#[cfg(all(windows, feature = "renderer-process", not(feature = "alloc-trace")))]
use verve_browser::system_heap::init as init_allocator;

#[cfg(all(
    any(target_os = "macos", all(windows, not(feature = "renderer-process"))),
    not(feature = "alloc-trace")
))]
fn init_allocator() {
    // Values from `mimalloc.h`'s `enum mi_option_e`.
    const MI_OPTION_EAGER_COMMIT: std::ffi::c_int = 3;
    const MI_OPTION_ABANDONED_PAGE_PURGE: std::ffi::c_int = 12;
    const MI_OPTION_PURGE_DELAY: std::ffi::c_int = 15;
    const MI_OPTION_ARENA_PURGE_MULT: std::ffi::c_int = 24;

    unsafe extern "C" {
        fn mi_option_set_default(option: std::ffi::c_int, value: std::ffi::c_long);
        fn mi_collect(force: bool);
    }

    fn purge() {
        // SAFETY: `MiMalloc` is the active global allocator and `mi_collect` is a thread-safe
        // mimalloc entry point that returns unused pages to the operating system.
        unsafe {
            mi_collect(true);
        }
    }

    // SAFETY: `MiMalloc` is the active global allocator; `mi_option_set_default` updates defaults
    // before worker threads start while still honoring explicit `MIMALLOC_*` env overrides.
    // Disabling eager segment commit and enabling immediate/abandoned purging keeps Windows
    // private commit close to actual live bytes instead of committing untouched 4 MiB segments.
    unsafe {
        mi_option_set_default(MI_OPTION_EAGER_COMMIT, 0);
        mi_option_set_default(MI_OPTION_ABANDONED_PAGE_PURGE, 1);
        mi_option_set_default(MI_OPTION_PURGE_DELAY, 0);
        mi_option_set_default(MI_OPTION_ARENA_PURGE_MULT, 1);
    }
    verve_electron::allocator::register_purge(purge);
}

#[cfg(all(target_os = "linux", target_env = "gnu", not(feature = "alloc-trace")))]
fn init_allocator() {
    fn purge() {
        unsafe extern "C" {
            fn malloc_trim(pad: usize) -> std::ffi::c_int;
        }
        // SAFETY: `malloc_trim(0)` is a thread-safe glibc extension that returns free pages to
        // the kernel without invalidating any live allocations.
        unsafe {
            let _ = malloc_trim(0);
        }
    }
    verve_electron::allocator::register_purge(purge);
}

#[cfg(not(all(
    any(
        target_os = "windows",
        target_os = "macos",
        all(target_os = "linux", target_env = "gnu")
    ),
    not(feature = "alloc-trace")
)))]
fn init_allocator() {}

fn main() -> ExitCode {
    init_allocator();
    verve_electron::trace::init();
    verve_electron::memtrace::init();
    let fuses = Fuses::embedded();
    // SAFETY: `main` has only just begun, so no other thread exists to use the environment.
    let stderr_file = unsafe {
        launcher::forget_ignored_env(&fuses);
        launcher::take_stderr_file()
    };
    #[cfg(feature = "renderer-process")]
    if let Some(status) = verve_electron::hub::worker_entry(|| {
        // 子进程只需要字体和页面光栅化，窗口和 GPU 由宿主持有。
        let system = gpui_platform::current_text_system();
        let text = std::sync::Arc::new(gpui::TextSystem::new(system.clone()));
        (
            std::sync::Arc::new(verve_webview::GpuiMeasurer::new(text)),
            std::sync::Arc::new(verve_browser::timeline::SystemGlyphs::for_renderer(system)),
        )
    }) {
        return status;
    }
    // A process that started this one for an app dropped on its page reads what this one says in
    // its file, and shows the error itself.
    let stderr_file = stderr_file.filter(|path| {
        launcher::is_page_stderr_file(path, &std::env::temp_dir(), launcher::parent_pid())
    });
    let started_by_a_page = stderr_file.is_some();
    if let Some(path) = &stderr_file {
        // Without the file, standard error is what it was: nowhere to say so.
        let _ = redirect_stderr(path);
    }
    let env = Env::from_process_under(&fuses);
    if launcher::attaches_console(&env) {
        attach_parent_console();
    }
    let mut args = std::env::args_os();
    let argv0 = args.next().unwrap_or_else(|| OsString::from("electron"));
    let mut rest: Vec<OsString> = args.collect();
    let headless = rest.first().is_some_and(|arg| arg == "--headless");
    if headless {
        rest.remove(0);
        attach_parent_console();
    }
    let (screenshot, trace) = match (
        path_flag(&mut rest, "--screenshot"),
        path_flag(&mut rest, "--trace"),
    ) {
        (Ok(screenshot), Ok(trace)) => (screenshot, trace),
        (Err(message), _) | (_, Err(message)) => return fail(&message),
    };
    if let Some(path) = trace
        && let Err(error) = verve_layout::trace::start(&path)
    {
        return fail(&format!("--trace: {}: {error}", path.display()));
    }
    match launcher::parse(rest, &launcher::exe_path(), &env) {
        Ok(Launch::Version) => print_line(&format!("v{}", verve_electron::ELECTRON_VERSION)),
        Ok(Launch::Abi) => print_line(verve_electron::MODULES_VERSION),
        Ok(Launch::Help) => print_line(USAGE),
        Ok(Launch::Interactive) => fail("REPL is not supported by Verve"),
        Ok(Launch::RunAsNode { args }) => {
            attach_parent_console();
            launcher::run_as_node(argv0, args)
        }
        Ok(Launch::Start(start)) => match boot_traced(*start, !headless) {
            Ok((hub, program)) if headless => finish(verve_electron::headless::run(&hub, program)),
            Ok((hub, program)) => match screenshot {
                Some(path) => finish(verve_gpui::run_screenshot(hub, program, path)),
                None => finish(verve_gpui::run(hub, program)),
            },
            Err(message) => fail(&message),
        },
        // The app named on the command line cannot be loaded. Electron shows a box for it: with no
        // console (the `.asar` dropped on `electron.exe` in Explorer) it is all that anyone sees.
        Err(message) => {
            let boxed = !headless
                && !started_by_a_page
                && std::env::var_os("VERVE_NO_SYSTEM_DIALOGS").is_none();
            let code = fail(&message);
            if boxed {
                launcher::show_launch_error(&message);
            }
            code
        }
    }
}

/// [`launcher::boot`], with the trace points before and after it, and the GPU warmed meanwhile
/// (`warm_gpu`: a window will open).
fn boot_traced(
    start: launcher::Start,
    warm_gpu: bool,
) -> Result<
    (
        std::sync::Arc<verve_electron::hub::Hub>,
        verve_electron::hub::Program,
    ),
    String,
> {
    verve_electron::trace::mark(verve_electron::trace::Point::ArgsParsed);
    if warm_gpu {
        verve_gpui::prewarm_gpu();
        verve_dom::canvas::prewarm_system_font_database();
    }
    let _ = std::thread::Builder::new()
        .name("realm-prewarm".into())
        .spawn(|| {
            let _ = verve::warm_realm_snapshot();
        });
    let booted = launcher::boot(start);
    #[cfg(feature = "renderer-process")]
    if let Ok((hub, _)) = &booted {
        hub.enable_renderer_processes(warm_gpu)
            .map_err(|e| e.to_string())?;
    }
    verve_electron::trace::mark(verve_electron::trace::Point::Booted);
    booted
}

/// Takes `<flag> <path>` (or `<flag>=<path>`) out of the arguments: `--screenshot`, the picture the
/// first window's page is drawn into before the app ends, and `--trace`, the file the Chrome Trace
/// Event JSON of the run is written to.
fn path_flag(args: &mut Vec<OsString>, flag: &str) -> Result<Option<std::path::PathBuf>, String> {
    let with_value = format!("{flag}=");
    let Some(at) = args
        .iter()
        .position(|arg| arg == flag || arg.to_string_lossy().starts_with(&with_value))
    else {
        return Ok(None);
    };
    let arg = args.remove(at);
    if let Some(path) = arg.to_string_lossy().strip_prefix(&with_value) {
        return Ok(Some(path.into()));
    }
    if at < args.len() {
        return Ok(Some(args.remove(at).into()));
    }
    Err(format!("{flag} needs a path"))
}

fn print_line(text: &str) -> ExitCode {
    // With no console and no file a write fails, and there is nobody to tell.
    let _ = writeln!(std::io::stdout(), "{text}");
    ExitCode::SUCCESS
}

fn fail(message: &str) -> ExitCode {
    let _ = writeln!(std::io::stderr(), "{message}");
    ExitCode::FAILURE
}

/// Ends the process with the app's code, whole: Windows takes 32 bits, and GPUI's own quit would
/// have ended a macOS process with 0.
fn finish(code: i32) -> ! {
    verve_electron::trace::report();
    // The isolates are not dropped: their JavaScript profiles are written now.
    verve::js_profile::flush();
    verve_layout::trace::finish();
    // A flush that fails has nowhere left to say so.
    let _ = (std::io::stdout().flush(), std::io::stderr().flush());
    std::process::exit(code)
}
