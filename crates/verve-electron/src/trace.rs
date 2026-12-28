//! `VERVE_TRACE_STARTUP`: when each stage of starting an app was reached, in microseconds since the
//! process was created, for `docs/electron/perf.md` and `scripts/temporary/electron-bench`.
//!
//! The variable is `1` to write to standard error, or the path of a file to append to. Every
//! thread marks the stage it reaches with [`mark`]; the first mark of a stage is the one kept, so
//! the figures are those of the app's first window. A mark that is off costs one relaxed atomic
//! read and a branch: no allocation, no formatting, no lock. What is on is kept in atomics and
//! written once, by [`report`], at exit; [`code_cache`] adds a line per isolate as it ends.
//!
//! "Since the process was created" is the operating system's own creation time on Windows. Where
//! this crate cannot read that, it is since [`init`], which is the first thing `main` does.

/// A stage of starting an app, in the order the first window goes through them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Point {
    /// The main process is about to run the app's entry script.
    MainScriptStart,
    /// The shell is up and `app` says `ready`.
    AppReady,
    /// `new BrowserWindow` has begun making the window and its page.
    CreateWindow,
    /// The page's realm has its document, `electron` module and preload set up.
    RendererRealm,
    /// The page's document has arrived and is committed.
    DocumentFetched,
    /// The preload script has run.
    PreloadDone,
    /// The page's `DOMContentLoaded` has fired.
    DomContentLoaded,
    /// The window's `webContents` says `did-finish-load`.
    DidFinishLoad,
    /// The window says `ready-to-show`.
    ReadyToShow,
    /// The shell drew the first frame of the window while it was shown.
    FirstPresent,
    /// The command line is parsed and the app is known to start (OS thread, `main`).
    ArgsParsed,
    /// The app's archive is open and the Hub made (OS thread, `launcher::boot` returned).
    Booted,
    /// GPUI's platform and `Application` exist: its fonts, DirectX devices and window class (OS thread).
    ShellPlatform,
    /// The platform's loop is running and GPUI calls the shell's start closure (OS thread).
    ShellRunning,
    /// The shell is set up and listening, just before the Hub starts the app (OS thread).
    ShellReady,
    /// `Hub::start` is about to make the main isolate's thread (OS thread).
    MainSpawn,
    /// The main isolate's thread runs its first line, `MainGuest::new` (main isolate thread).
    MainThread,
    /// The main isolate's `Runtime` is made, before the Node globals and `electron` API (main isolate).
    MainRuntime,
    /// `MainGuest::new` ends: realm, Node globals and the `electron` state installed (main isolate).
    MainGuestReady,
    /// The first job, `MainGuest::run`, begins (main isolate).
    MainRun,
    /// A page's isolate thread runs its first line, `RendererGuest::new` (renderer thread).
    RendererThread,
    /// The page's `Runtime` is made, before network, document and preload (renderer thread).
    RendererRuntime,
    /// Layout first asks the text system to resolve a font family (renderer thread).
    FirstResolve,
    /// Layout has shaped its first run of text (renderer thread).
    FirstShaped,
    /// Layout's first pass is over (`finish_layout`, renderer thread).
    LayoutFinished,
    /// The shell takes `CreateWindow` from its queue (OS thread).
    ShellCreateWindow,
    /// GPUI has opened the window: HWND, swap chain and GPU device (OS thread).
    WindowOpened,
    /// The shell has shown the window and asked for a frame (OS thread).
    WindowShown,
    /// The window is handed the first display list its page published (OS thread).
    FirstList,
    /// GPUI's first draw of the window's view, shown or not (OS thread).
    FirstDraw,
    /// The renderer's first published view with a display list (renderer thread).
    FirstPublish,
    /// The shell takes the first view of a page out of the Hub to hand its window (OS thread).
    ShellView,
    /// The window is about to be handed its first display list (OS thread).
    ListStart,
    /// Layout's first font resolve returns (renderer thread).
    ResolveDone,
    /// Layout's first font metrics are read (renderer thread).
    MetricsDone,
    /// Layout's first shaping begins, past the cache lookup (renderer thread).
    ShapeStart,
    /// The window is attached and placed, before its page is hooked up (OS thread).
    WindowAttached,
    /// `ShowWindow` and `SetForegroundWindow` returned (OS thread).
    NativeShown,
    /// The renderer's isolate calls the Hub to say a view is ready (renderer thread).
    PublishWake,
    /// `Shell::draw` runs with a window open, before asking for its view (OS thread).
    ShellDraw,
}

#[cfg(not(feature = "diagnostics"))]
mod disabled {
    use std::fmt;

    use verve::CodeCacheStats;

    use super::Point;

    #[inline]
    pub fn init() {}

    #[inline]
    pub fn enabled() -> bool {
        false
    }

    #[inline]
    pub fn mark(_point: Point) {}

    #[inline]
    pub fn report() {}

    #[inline]
    pub fn set_role(_role: fmt::Arguments) {}

    #[inline]
    pub fn page_fetched() {}

    #[inline]
    pub fn page_title(_title: &str) {}

    #[inline]
    pub fn page_dom_ready() {}

    #[inline]
    pub fn page_published() {}

    #[inline]
    pub fn first_present() {}

    #[inline]
    pub fn code_cache(_role: fmt::Arguments, _stats: Option<CodeCacheStats>) {}
}

#[cfg(not(feature = "diagnostics"))]
pub use disabled::{
    code_cache, enabled, first_present, init, mark, page_dom_ready, page_fetched, page_published,
    page_title, report, set_role,
};

#[cfg(feature = "diagnostics")]
mod active {
    use std::cell::{Cell, RefCell};
    use std::fmt::{self, Write as _};
    use std::io::Write as _;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::sync::{Mutex, OnceLock};
    use std::time::{Duration, Instant};

    use verve::CodeCacheStats;
    use verve::timing::{self, Accounts, ScriptRun};

    use super::Point;

    impl Point {
        const ALL: [Point; 40] = [
            Point::ArgsParsed,
            Point::Booted,
            Point::ShellPlatform,
            Point::ShellRunning,
            Point::ShellReady,
            Point::MainSpawn,
            Point::MainThread,
            Point::MainRuntime,
            Point::MainGuestReady,
            Point::MainRun,
            Point::MainScriptStart,
            Point::AppReady,
            Point::CreateWindow,
            Point::RendererRealm,
            Point::DocumentFetched,
            Point::PreloadDone,
            Point::DomContentLoaded,
            Point::DidFinishLoad,
            Point::ReadyToShow,
            Point::FirstPresent,
            Point::RendererThread,
            Point::RendererRuntime,
            Point::FirstResolve,
            Point::FirstShaped,
            Point::LayoutFinished,
            Point::ShellCreateWindow,
            Point::WindowOpened,
            Point::WindowShown,
            Point::FirstList,
            Point::FirstDraw,
            Point::FirstPublish,
            Point::ShellView,
            Point::ListStart,
            Point::ResolveDone,
            Point::MetricsDone,
            Point::ShapeStart,
            Point::WindowAttached,
            Point::NativeShown,
            Point::PublishWake,
            Point::ShellDraw,
        ];

        /// The name the report gives the stage.
        fn name(self) -> &'static str {
            match self {
                Point::MainScriptStart => "main_script_start",
                Point::AppReady => "app_ready",
                Point::CreateWindow => "create_window",
                Point::RendererRealm => "renderer_realm",
                Point::DocumentFetched => "document_fetched",
                Point::PreloadDone => "preload_done",
                Point::DomContentLoaded => "dom_content_loaded",
                Point::DidFinishLoad => "did_finish_load",
                Point::ReadyToShow => "ready_to_show",
                Point::FirstPresent => "first_present",
                Point::ArgsParsed => "args_parsed",
                Point::Booted => "booted",
                Point::ShellPlatform => "shell_platform",
                Point::ShellRunning => "shell_running",
                Point::ShellReady => "shell_ready",
                Point::MainSpawn => "main_spawn",
                Point::MainThread => "main_thread",
                Point::MainRuntime => "main_runtime",
                Point::MainGuestReady => "main_guest_ready",
                Point::MainRun => "main_run",
                Point::RendererThread => "renderer_thread",
                Point::RendererRuntime => "renderer_runtime",
                Point::FirstResolve => "first_resolve",
                Point::FirstShaped => "first_shaped",
                Point::LayoutFinished => "layout_finished",
                Point::ShellCreateWindow => "shell_create_window",
                Point::WindowOpened => "window_opened",
                Point::WindowShown => "window_shown",
                Point::FirstList => "first_list",
                Point::FirstDraw => "first_draw",
                Point::FirstPublish => "first_publish",
                Point::ShellView => "shell_view",
                Point::ListStart => "list_start",
                Point::ResolveDone => "resolve_done",
                Point::MetricsDone => "metrics_done",
                Point::ShapeStart => "shape_start",
                Point::WindowAttached => "window_attached",
                Point::NativeShown => "native_shown",
                Point::PublishWake => "publish_wake",
                Point::ShellDraw => "shell_draw",
            }
        }
    }

    /// Where the report goes.
    enum Sink {
        Stderr,
        File(PathBuf),
    }

    /// When the trace began, and how long the process had been alive by then.
    struct Epoch {
        began: Instant,
        already: u64,
    }

    static ON: AtomicBool = AtomicBool::new(false);
    static EPOCH: OnceLock<Epoch> = OnceLock::new();
    static SINK: OnceLock<Sink> = OnceLock::new();
    /// Microseconds since the process was created, plus one, of each [`Point`]'s first mark; `0`
    /// for one not reached.
    static AT: [AtomicU64; Point::ALL.len()] = [const { AtomicU64::new(0) }; Point::ALL.len()];

    /// Starts tracing if `VERVE_TRACE_STARTUP` asks for it: `1` for standard error, anything else
    /// that is not empty or `0` is the file to append to. Call it first in `main`.
    pub fn init() {
        let Some(value) =
            std::env::var_os("VERVE_TRACE_STARTUP").filter(|v| !v.is_empty() && v != "0")
        else {
            return;
        };
        let sink = if value == "1" {
            Sink::Stderr
        } else {
            Sink::File(value.into())
        };
        if SINK.set(sink).is_ok() {
            let already = process_age_us();
            let _ = EPOCH.set(Epoch {
                began: Instant::now(),
                already,
            });
            ON.store(true, Ordering::Release);
            timing::enable(script_line);
        }
    }

    /// Whether the trace is on.
    pub fn enabled() -> bool {
        ON.load(Ordering::Relaxed)
    }

    /// Notes that `point` was reached, unless it was before.
    #[inline]
    pub fn mark(point: Point) {
        if ON.load(Ordering::Relaxed) {
            record(point);
        }
    }

    #[cold]
    fn record(point: Point) {
        let Some(epoch) = EPOCH.get() else {
            return;
        };
        let us = epoch.already + epoch.began.elapsed().as_micros() as u64;
        // A stage already marked keeps its first time; the failure is the answer.
        let _ = AT[point as usize].compare_exchange(0, us + 1, Ordering::AcqRel, Ordering::Relaxed);
    }

    /// Writes the stages reached, as one line of `name=microseconds` pairs after `init=` (how old
    /// the process was when the trace began).
    pub fn report() {
        crate::memtrace::exit();
        if !enabled() {
            return;
        }
        let mut line = String::from("verve-trace points");
        if let Some(epoch) = EPOCH.get() {
            line.push_str(&format!(" init={}", epoch.already));
        }
        for point in Point::ALL {
            match AT[point as usize].load(Ordering::Acquire) {
                0 => {}
                at => line.push_str(&format!(" {}={}", point.name(), at - 1)),
            }
        }
        write_line(format_args!("{line}"));
    }

    thread_local! {
        /// When this thread's document arrived, if it is the owner.
        static FETCHED: Cell<Option<Instant>> = const { Cell::new(None) };
        /// What the scripts this thread runs call it in the trace: `main`, `renderer-3`.
        static ROLE: RefCell<String> = const { RefCell::new(String::new()) };
        /// Whether this thread is the renderer whose accounts the trace keeps.
        static OWNS: Cell<bool> = const { Cell::new(false) };
    }

    /// The renderer that got its document first, whose accounts are kept.
    static OWNER: AtomicBool = AtomicBool::new(false);
    static PRESENT: AtomicBool = AtomicBool::new(false);
    /// What the owner's accounts were when it last published a view, and when.
    static LATEST: Mutex<Option<(u64, Accounts)>> = Mutex::new(None);

    /// Names this thread's scripts in the trace.
    pub fn set_role(role: fmt::Arguments) {
        if enabled() {
            ROLE.with(|r| *r.borrow_mut() = role.to_string());
        }
    }

    fn since_us(at: Instant) -> u64 {
        EPOCH.get().map_or(0, |e| {
            e.already + at.saturating_duration_since(e.began).as_micros() as u64
        })
    }

    /// A path or address as the file name, and the `.asar` it is in: `app.js@obsidian.asar`.
    fn short(url: &str) -> String {
        let url = url.split(['?', '#']).next().unwrap_or(url);
        let mut parts = url.rsplit(['/', '\\']);
        let file = parts.next().filter(|f| !f.is_empty()).unwrap_or("-");
        let asar = parts.find(|p| p.to_ascii_lowercase().ends_with(".asar"));
        let name = asar.map_or_else(|| file.to_owned(), |asar| format!("{file}@{asar}"));
        name.replace(char::is_whitespace, "_")
    }

    /// One line for a script: what `verve::timing` reports as each ends.
    fn script_line(run: &ScriptRun) {
        ROLE.with(|role| {
        write_line(format_args!(
            "verve-trace script role={} kind={} url={} bytes={} cache={} compile_us={} run_us={} \
             self_us={} at_us={}",
            role.borrow(),
            run.kind,
            short(run.url),
            run.bytes,
            run.cache,
            run.compile_us,
            run.run_us,
            run.self_us,
            since_us(run.started),
        ));
    });
    }

    /// A page's document has arrived. The first page to get one is the one whose accounts are kept,
    /// from here.
    pub fn page_fetched() {
        mark(Point::DocumentFetched);
        if enabled() && !OWNER.swap(true, Ordering::AcqRel) {
            OWNS.set(true);
            timing::reset();
            // The periodic lines are written by the page's thread, in whatever turn it is in, as
            // the first span of its accounts to end after each second: see `tick`.
            FETCHED.set(Some(Instant::now()));
            timing::set_tick(tick);
            timing::tick_at(Instant::now() + Duration::from_secs(1));
        }
    }

    /// How long after the document the owner's accounts are written for.
    const WATCH: Duration = Duration::from_secs(20);

    /// A span of the owner's thread ended after the second the last line was due: its accounts so far,
    /// cumulative since `document_fetched`, as `stage=t<seconds>`. A job that runs for several seconds
    /// is written at its first span's end after each second, not in the middle of a span (the spans
    /// open then, such as the script running, are not in the line yet).
    fn tick() {
        let Some(base) = FETCHED.get() else { return };
        let wall = base.elapsed();
        if wall > WATCH + Duration::from_secs(1) {
            return;
        }
        let secs = wall.as_secs();
        accounts(
            &format!("t{secs}"),
            since_us(Instant::now()),
            &timing::snapshot(),
            "",
        );
        timing::tick_at(base + Duration::from_secs(secs + 1));
    }

    /// The page's title changed to `title`: the accounts at that moment, as `stage=title`.
    pub fn page_title(title: &str) {
        if enabled() && OWNS.get() && FETCHED.get().is_some_and(|base| base.elapsed() <= WATCH) {
            let title = title
                .replace('%', "%25")
                .replace(' ', "%20")
                .replace(['\n', '\r'], "");
            let extra = format!(" title={title}");
            accounts(
                "title",
                since_us(Instant::now()),
                &timing::snapshot(),
                &extra,
            );
        }
    }

    /// A page's `DOMContentLoaded` has fired.
    pub fn page_dom_ready() {
        mark(Point::DomContentLoaded);
        if enabled() && OWNS.get() {
            accounts(
                "dom_content_loaded",
                since_us(Instant::now()),
                &timing::snapshot(),
                "",
            );
        }
    }

    /// The page has published a view: its accounts so far are what the first frame will have cost.
    pub fn page_published() {
        if enabled() && OWNS.get() && !PRESENT.load(Ordering::Relaxed) {
            let at = since_us(Instant::now());
            if let Ok(mut latest) = LATEST.lock() {
                *latest = Some((at, timing::snapshot()));
            }
        }
    }

    /// The shell drew the first frame of a window while it was shown.
    pub fn first_present() {
        mark(Point::FirstPresent);
        if enabled()
            && !PRESENT.swap(true, Ordering::AcqRel)
            && let Ok(mut latest) = LATEST.lock()
            && let Some((at, acc)) = latest.take()
        {
            accounts("first_present", at, &acc, "");
        }
    }

    /// One line of a page's accounts: each is `microseconds/spans`, exclusive of the others, so that
    /// with `other_us` they add up to `wall_us` since the document arrived.
    fn accounts(stage: &str, at: u64, acc: &Accounts, extra: &str) {
        let mut line = format!(
            "verve-trace accounts stage={stage} at_us={at} wall_us={}",
            acc.wall_us
        );
        for (i, name) in timing::NAMES.iter().enumerate() {
            let _ = write!(line, " {name}={}/{}", acc.us[i], acc.n[i]);
        }
        let other = acc.wall_us.saturating_sub(acc.us.iter().sum());
        let _ = write!(
            line,
            " other_us={other} file_bytes={} host_calls={} gc_runs={} main_file={}/{}/{}",
            acc.file_bytes,
            acc.host_calls,
            acc.gc,
            acc.main_files[0],
            acc.main_files[1],
            acc.main_files[2],
        );
        for (name, count) in timing::COUNTERS.iter().zip(acc.counts) {
            let _ = write!(line, " {name}={count}");
        }
        let mut forced: Vec<_> = acc.forced.iter().collect();
        forced.sort_by_key(|(_, row)| std::cmp::Reverse(row[1]));
        line.push_str(" forced_top=");
        for (i, (name, [n, us])) in forced.into_iter().take(8).enumerate() {
            let _ = write!(line, "{}{name}:{n}:{us}", if i > 0 { "," } else { "" });
        }
        line.push_str(extra);
        let mut ipc: Vec<_> = acc.ipc.iter().collect();
        ipc.sort_by_key(|(_, row)| std::cmp::Reverse(row[1]));
        line.push_str(" ipc_top=");
        for (i, (name, [n, total, max])) in ipc.into_iter().take(5).enumerate() {
            let name = name.replace(char::is_whitespace, "_");
            let _ = write!(
                line,
                "{}{name}:{n}:{total}:{max}",
                if i > 0 { "," } else { "" }
            );
        }
        line.push_str(" file_slow=");
        for (i, (name, us)) in acc.slow_files.iter().enumerate() {
            let _ = write!(line, "{}{}:{us}", if i > 0 { "," } else { "" }, short(name));
        }
        write_line(format_args!("{line}"));
    }

    /// Writes what the code cache of the isolate `role` ("main", "renderer 3") did, as the isolate
    /// ends. `None` is an isolate with no cache set.
    pub fn code_cache(role: fmt::Arguments, stats: Option<CodeCacheStats>) {
        if !enabled() {
            return;
        }
        let Some(s) = stats else {
            return write_line(format_args!("verve-trace code-cache {role} off"));
        };
        write_line(format_args!(
            "verve-trace code-cache {role} hits={} misses={} refused={} stored={} cjs_hits={} \
         cjs_misses={} cjs_refused={} cjs_stored={} cjs_skipped={} script_hits={}          script_misses={} script_refused={} script_stored={} script_skipped={}",
            s.hits,
            s.misses,
            s.refused,
            s.stored,
            s.cjs_hits,
            s.cjs_misses,
            s.cjs_refused,
            s.cjs_stored,
            s.cjs_skipped,
            s.script_hits,
            s.script_misses,
            s.script_refused,
            s.script_stored,
            s.script_skipped,
        ));
    }

    /// One line to the sink. A write that fails has nowhere left to say so.
    fn write_line(line: fmt::Arguments) {
        // One write of the whole line: isolates end at the same time, and a line written piece by
        // piece (as `writeln!` on an unbuffered file does) comes out interleaved with another's.
        let line = format!("{line}\n");
        match SINK.get() {
            Some(Sink::Stderr) => {
                let _ = std::io::stderr().lock().write_all(line.as_bytes());
            }
            Some(Sink::File(path)) => {
                let opened = std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(path);
                if let Ok(mut file) = opened {
                    let _ = file.write_all(line.as_bytes());
                }
            }
            None => {}
        }
    }

    /// Microseconds since the operating system created this process.
    #[cfg(windows)]
    fn process_age_us() -> u64 {
        use windows_sys::Win32::Foundation::FILETIME;
        use windows_sys::Win32::System::SystemInformation::GetSystemTimePreciseAsFileTime;
        use windows_sys::Win32::System::Threading::{GetCurrentProcess, GetProcessTimes};

        let zero = FILETIME {
            dwLowDateTime: 0,
            dwHighDateTime: 0,
        };
        let (mut created, mut exited, mut kernel, mut user, mut now) =
            (zero, zero, zero, zero, zero);
        // SAFETY: five out-pointers to FILETIMEs, which the calls fill.
        unsafe {
            GetProcessTimes(
                GetCurrentProcess(),
                &mut created,
                &mut exited,
                &mut kernel,
                &mut user,
            );
            GetSystemTimePreciseAsFileTime(&mut now);
        }
        let ticks = |t: FILETIME| u64::from(t.dwHighDateTime) << 32 | u64::from(t.dwLowDateTime);
        // FILETIME counts 100 ns.
        ticks(now).saturating_sub(ticks(created)) / 10
    }

    /// Without the operating system's creation time, the trace begins at `init`.
    #[cfg(not(windows))]
    fn process_age_us() -> u64 {
        0
    }
}

#[cfg(feature = "diagnostics")]
pub use active::{
    code_cache, enabled, first_present, init, mark, page_dom_ready, page_fetched, page_published,
    page_title, report, set_role,
};
