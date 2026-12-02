//! What Verve says on the terminal: its own diagnostics (`VERVE_ELECTRON_LOG`), the console of a
//! page when it is asked for, and the text `openDevTools()` dumps.
//!
//! Electron writes a page's console to the terminal only when logging is on
//! (`ELECTRON_ENABLE_LOGGING`, `--enable-logging`; Electron 39.8.10 writes nothing otherwise), so
//! that is the rule here, and `VERVE_ELECTRON_LOG=console` and an open DevTools are the other two
//! ways to ask. The diagnostics are `RUST_LOG`-like: `VERVE_ELECTRON_LOG=ipc,load=debug` names
//! categories and, after `=`, the level of each (`error`, `warn`, `info` by default, `debug`,
//! `trace`); `all` names every category. A category that is off costs one atomic read, which is
//! why this is a table and a macro and not a logging crate.

use std::fmt;
use std::fs::File;
use std::io::{IsTerminal, Write};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use verve::Level;

use crate::ids::ContentsId;

/// What a diagnostic line is about.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Category {
    /// The console of a page, written to the terminal.
    Console,
    /// Every message of `ipcMain` and `ipcRenderer`.
    Ipc,
    /// Windows and pages: what they report of their life.
    Lifecycle,
    /// Addresses a page loads.
    Load,
    /// What the main process asks of the shell's windows.
    Shell,
    /// What a person did to a window.
    Input,
    /// Timings.
    Perf,
    /// The packed app.
    Asar,
    /// Custom schemes and `protocol.handle`.
    Protocol,
}

impl Category {
    const ALL: [Category; 9] = [
        Category::Console,
        Category::Ipc,
        Category::Lifecycle,
        Category::Load,
        Category::Shell,
        Category::Input,
        Category::Perf,
        Category::Asar,
        Category::Protocol,
    ];

    /// The name `VERVE_ELECTRON_LOG` and the lines use.
    pub fn name(self) -> &'static str {
        match self {
            Category::Console => "console",
            Category::Ipc => "ipc",
            Category::Lifecycle => "lifecycle",
            Category::Load => "load",
            Category::Shell => "shell",
            Category::Input => "input",
            Category::Perf => "perf",
            Category::Asar => "asar",
            Category::Protocol => "protocol",
        }
    }
}

/// How much a diagnostic line matters; a category set to a level shows that level and the ones
/// above it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Severity {
    Error = 1,
    Warn,
    Info,
    Debug,
    Trace,
}

impl Severity {
    fn named(name: &str) -> Option<Self> {
        Some(match name {
            "error" => Self::Error,
            "warn" => Self::Warn,
            "info" => Self::Info,
            "debug" => Self::Debug,
            "trace" => Self::Trace,
            _ => return None,
        })
    }
}

/// The levels `VERVE_ELECTRON_LOG` set, a category at a time; `0` is off.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Filter([u8; Category::ALL.len()]);

impl Filter {
    /// Reads `ipc,load=debug`: names without a level are `info`; later entries win; a name or a
    /// level that means nothing is ignored.
    pub fn parse(text: &str) -> Self {
        let mut filter = Self::default();
        for entry in text.split(',').map(str::trim).filter(|e| !e.is_empty()) {
            let (name, level) = entry.split_once('=').unwrap_or((entry, "info"));
            let Some(level) = Severity::named(level.trim()) else {
                continue;
            };
            match name.trim() {
                "all" => filter.0 = [level as u8; Category::ALL.len()],
                name => {
                    if let Some(at) = Category::ALL.iter().position(|c| c.name() == name) {
                        filter.0[at] = level as u8;
                    }
                }
            }
        }
        filter
    }
}

/// Where the lines go.
enum Sink {
    Stderr,
    /// `VERVE_ELECTRON_LOG_FILE`: the diagnostics are appended here; the console stays on stderr.
    File(Mutex<File>),
    /// A test reads what was written.
    Memory(Mutex<Vec<u8>>),
}

/// The terminal's output of one app.
pub struct Log {
    levels: [AtomicU8; Category::ALL.len()],
    sink: Sink,
    colors: bool,
    /// Whether every page's console goes to the terminal.
    console: AtomicBool,
}

impl Log {
    fn with(filter: Filter, sink: Sink, colors: bool) -> Self {
        Self {
            levels: filter.0.map(AtomicU8::new),
            console: AtomicBool::new(filter.0[Category::Console as usize] != 0),
            sink,
            colors,
        }
    }

    /// A log that keeps what it writes, for [`Log::written`]: how a test reads the terminal.
    pub fn to_memory(filter: Filter) -> Self {
        Self::with(filter, Sink::Memory(Mutex::default()), false)
    }

    /// The log this process's environment asks for: `VERVE_ELECTRON_LOG`, `VERVE_ELECTRON_LOG_FILE`,
    /// `ELECTRON_ENABLE_LOGGING`, and for the colours `NO_COLOR`, `FORCE_COLOR` and whether
    /// standard error is a terminal.
    pub fn from_environment() -> Self {
        let env = |name: &str| std::env::var(name).ok();
        let filter = Filter::parse(&env("VERVE_ELECTRON_LOG").unwrap_or_default());
        let sink = env("VERVE_ELECTRON_LOG_FILE")
            .and_then(|path| {
                let open = File::options().create(true).append(true).open(path);
                open.ok().map(Mutex::new)
            })
            .map_or(Sink::Stderr, Sink::File);
        let colors = wants_color(
            env("FORCE_COLOR").as_deref(),
            env("NO_COLOR").as_deref(),
            std::io::stderr().is_terminal(),
        );
        let log = Self::with(filter, sink, colors);
        if enabled_by(env("ELECTRON_ENABLE_LOGGING").as_deref()) {
            log.set_console(true);
        }
        log
    }

    /// Whether a line of `category` at `severity` is written: one atomic read.
    pub fn enabled(&self, category: Category, severity: Severity) -> bool {
        severity as u8 <= self.levels[category as usize].load(Ordering::Relaxed)
    }

    /// Writes a diagnostic line; callers ask [`Log::enabled`] first (see [`diag!`]).
    pub fn write(&self, category: Category, severity: Severity, line: fmt::Arguments) {
        let level = match severity {
            Severity::Error => ":error",
            Severity::Warn => ":warn",
            _ => "",
        };
        let text = format!("[verve:{}{level}] {line}", category.name());
        match &self.sink {
            Sink::File(file) => {
                let mut file = file.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                // A diagnostic that cannot be written is not worth stopping the app for.
                let _ = writeln!(file, "{text}");
            }
            _ => self.terminal(&text),
        }
    }

    /// Writes `text` and a newline on the terminal: standard error, or what a test reads.
    pub fn terminal(&self, text: &str) {
        match &self.sink {
            Sink::Memory(kept) => {
                let mut kept = kept.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                kept.extend_from_slice(text.as_bytes());
                kept.push(b'\n');
            }
            _ => {
                // Standard error that is closed has nobody to tell.
                let _ = writeln!(std::io::stderr().lock(), "{text}");
            }
        }
    }

    /// What a [`Log::to_memory`] has written so far.
    pub fn written(&self) -> String {
        match &self.sink {
            Sink::Memory(kept) => {
                let kept = kept.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                String::from_utf8_lossy(&kept).into_owned()
            }
            _ => String::new(),
        }
    }

    /// Whether anything is written to the terminal on its own: a category is on, or logging is.
    pub fn writes_anything(&self) -> bool {
        self.console() || self.levels.iter().any(|l| l.load(Ordering::Relaxed) != 0)
    }

    /// Whether every page's console is written to the terminal (logging is on).
    pub fn console(&self) -> bool {
        self.console.load(Ordering::Relaxed)
    }

    /// Turns the terminal output of every page's console on, as `--enable-logging` does.
    pub fn set_console(&self, on: bool) {
        self.console.store(on, Ordering::Relaxed);
    }

    /// One line of the console of page `contents`:
    /// `[renderer:<id> <file>:<line>] <message>`, coloured by level on a terminal.
    pub fn console_line(&self, contents: ContentsId, level: Level, at: (&str, u32), message: &str) {
        let (file, line) = at;
        let file = file.rsplit(['/', '\\']).next().unwrap_or(file);
        let place = if file.is_empty() {
            format!("renderer:{contents}")
        } else {
            format!("renderer:{contents} {file}:{line}")
        };
        let text = format!("[{place}] {message}");
        let color = match level {
            Level::Warn => "\x1b[33m",
            Level::Error => "\x1b[31m",
            Level::Debug => "\x1b[2m",
            Level::Log | Level::Info => "",
        };
        if self.colors && !color.is_empty() {
            self.terminal(&format!("{color}{text}\x1b[0m"));
        } else {
            self.terminal(&text);
        }
    }
}

/// The log of this process, made from its environment on first use.
pub(crate) fn process_log() -> &'static Arc<Log> {
    static GLOBAL: OnceLock<Arc<Log>> = OnceLock::new();
    GLOBAL.get_or_init(|| Arc::new(Log::from_environment()))
}

/// Writes a diagnostic line when its category is on: `diag!(log, Ipc, Info, "send {channel}")`.
macro_rules! diag {
    ($log:expr, $category:ident, $severity:ident, $($line:tt)+) => {
        if $log.enabled($crate::log::Category::$category, $crate::log::Severity::$severity) {
            $log.write(
                $crate::log::Category::$category,
                $crate::log::Severity::$severity,
                format_args!($($line)+),
            );
        }
    };
}
pub(crate) use diag;

/// `eprintln!` that ignores a failed write. A program whose terminal has gone, or whose pipe was
/// closed by the process that started it, must not die of its own output: `eprintln!` panics on
/// every error but a missing handle (a pipe that is closed answers `EPIPE`, or error 232 on
/// Windows).
macro_rules! stderr {
    ($($line:tt)+) => {{
        use std::io::Write as _;
        let _ = writeln!(std::io::stderr(), $($line)+);
    }};
}
pub(crate) use stderr;

/// A line on standard error, for crates that cannot reach [`stderr!`]; a failed write is dropped.
pub fn stderr_line(line: fmt::Arguments) {
    let _ = writeln!(std::io::stderr(), "{line}");
}

/// `println!` that ignores a failed write, for the same reason as [`stderr!`].
macro_rules! stdout {
    ($($line:tt)+) => {{
        use std::io::Write as _;
        let _ = writeln!(std::io::stdout(), $($line)+);
    }};
}
pub(crate) use stdout;

/// `ELECTRON_ENABLE_LOGGING` as Electron 39.8.10 reads it on Windows: any value that is set
/// turns logging on, `0` and `false` too (tests/electron/devtools/expected/logging-env.txt).
fn enabled_by(value: Option<&str>) -> bool {
    value.is_some_and(|v| !v.is_empty())
}

/// Whether colours are written, in the order of Node 22's `lib/internal/tty.js`: a `FORCE_COLOR`
/// that is empty, `1`, `true`, `2` or `3` turns them on and any other value off, whatever else is
/// set; without it, a `NO_COLOR` with any value, even an empty one, turns them off; otherwise
/// they follow whether the output is a terminal.
fn wants_color(force: Option<&str>, no_color: Option<&str>, is_terminal: bool) -> bool {
    match (force, no_color) {
        (Some(force), _) => matches!(force, "" | "1" | "true" | "2" | "3"),
        (None, Some(_)) => false,
        (None, None) => is_terminal,
    }
}

/// Gives a process that has no console one, so that what it writes on the terminal (what the main
/// process prints, the logging switches, the diagnostics, the warnings of the switches it cannot
/// honour) reaches the terminal that started it, as Chromium's `RouteStdioToConsole(false)` does
/// for Electron's `electron.exe` (`base/process/launch_win.cc`).
///
/// It follows that function. When standard output or standard error is already a valid stream (a
/// file, a pipe, or the console handles `cli.js` hands on with `stdio: 'inherit'`) it does nothing
/// at all: the process stays without a console, so a Ctrl+C in the terminal reaches the process
/// that started it and not this one. Otherwise it attaches to the parent's console and points
/// standard output and error at `CONOUT$`, opened for reading and writing as Chromium's `freopen`
/// does, so that Rust sees a console and writes Unicode to it. `AttachConsole` resets the standard
/// handles, so a standard input that was a pipe or a file is put back.
#[cfg(windows)]
pub fn attach_parent_console() {
    use windows_sys::Win32::Foundation::{
        GENERIC_READ, GENERIC_WRITE, HANDLE, INVALID_HANDLE_VALUE,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, FILE_SHARE_READ, FILE_SHARE_WRITE, FILE_TYPE_UNKNOWN, GetFileType,
        OPEN_EXISTING,
    };
    use windows_sys::Win32::System::Console::{
        ATTACH_PARENT_PROCESS, AttachConsole, GetStdHandle, STD_ERROR_HANDLE, STD_INPUT_HANDLE,
        STD_OUTPUT_HANDLE, SetStdHandle,
    };
    let conout: Vec<u16> = "CONOUT$\0".encode_utf16().collect();
    // SAFETY: the calls take no pointer but `conout`, which ends with a NUL and outlives them, and
    // a null security descriptor and template, which they allow.
    unsafe {
        let valid = |handle: HANDLE| {
            !handle.is_null()
                && handle != INVALID_HANDLE_VALUE
                && GetFileType(handle) != FILE_TYPE_UNKNOWN
        };
        let (out, err, input) = (
            GetStdHandle(STD_OUTPUT_HANDLE),
            GetStdHandle(STD_ERROR_HANDLE),
            GetStdHandle(STD_INPUT_HANDLE),
        );
        if valid(out) || valid(err) || AttachConsole(ATTACH_PARENT_PROCESS) == 0 {
            return;
        }
        for which in [STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
            let console = CreateFileW(
                conout.as_ptr(),
                GENERIC_READ | GENERIC_WRITE,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                std::ptr::null(),
                OPEN_EXISTING,
                0,
                std::ptr::null_mut(),
            );
            if console != INVALID_HANDLE_VALUE {
                SetStdHandle(which, console);
            }
        }
        if valid(input) {
            SetStdHandle(STD_INPUT_HANDLE, input);
        }
    }
}

/// Elsewhere a program started from a terminal already writes to it.
#[cfg(not(windows))]
pub fn attach_parent_console() {}

/// `path`, opened for writing without making it, emptying it or following a link.
fn open_empty_file(path: &std::path::Path) -> std::io::Result<File> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT;
        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let file = options.open(path)?;
    let meta = file.metadata()?;
    #[cfg(windows)]
    let reparse = {
        use std::os::windows::fs::MetadataExt;
        meta.file_attributes() & 0x400 != 0
    };
    #[cfg(not(windows))]
    let reparse = false;
    // What was checked is what was opened, and nothing else is another name for it: a hard link
    // to a file of someone else's would be written to through this one.
    #[cfg(unix)]
    let links = {
        use std::os::unix::fs::MetadataExt;
        u64::from(u32::try_from(meta.nlink()).unwrap_or(u32::MAX))
    };
    #[cfg(windows)]
    let links = {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Storage::FileSystem::{
            BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle,
        };
        // SAFETY: the handle is open for the call, and the struct is the size the API expects.
        unsafe {
            let mut info: BY_HANDLE_FILE_INFORMATION = std::mem::zeroed();
            if GetFileInformationByHandle(file.as_raw_handle(), &mut info) == 0 {
                return Err(std::io::Error::last_os_error());
            }
            u64::from(info.nNumberOfLinks)
        }
    };
    if reparse || !meta.is_file() || meta.len() != 0 || links != 1 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "not an empty plain file",
        ));
    }
    Ok(file)
}

/// Points this process's standard error at the file `path`: what the process that started it asked
/// for with `VERVE_STDERR_FILE`, so that it can read what this one said after it is gone and this
/// one does not write into a pipe nobody reads. The file must be there, empty and a plain file; it
/// is not made, not emptied, and a link is not followed (`O_NOFOLLOW`, or on Windows
/// `FILE_FLAG_OPEN_REPARSE_POINT` and a refusal of a reparse point).
///
/// # Errors
///
/// The file is not an existing, empty, plain file, or the descriptor cannot be replaced.
pub fn redirect_stderr(path: &std::path::Path) -> std::io::Result<()> {
    let file = open_empty_file(path)?;
    #[cfg(windows)]
    {
        use std::os::windows::io::IntoRawHandle;
        use windows_sys::Win32::System::Console::{STD_ERROR_HANDLE, SetStdHandle};
        // SAFETY: the handle is an open file, which this process keeps for the rest of its life.
        if unsafe { SetStdHandle(STD_ERROR_HANDLE, file.into_raw_handle()) } == 0 {
            return Err(std::io::Error::last_os_error());
        }
    }
    #[cfg(unix)]
    {
        use std::os::fd::AsRawFd;
        // SAFETY: `dup2` takes two descriptors, both open.
        if unsafe { libc::dup2(file.as_raw_fd(), 2) } < 0 {
            return Err(std::io::Error::last_os_error());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The two tests that put another handle in place of this process's standard error take turns:
    /// the process has one, and the tests run on threads.
    #[cfg(windows)]
    static STDERR_SWAP: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// What a started app's standard error is once the welcome page that started it is gone: a
    /// pipe with no reader. Writing to it must not panic.
    #[test]
    #[cfg(windows)]
    fn a_line_to_a_pipe_nobody_reads_is_dropped_not_a_panic() {
        use windows_sys::Win32::Foundation::CloseHandle;
        use windows_sys::Win32::System::Console::{GetStdHandle, STD_ERROR_HANDLE, SetStdHandle};
        use windows_sys::Win32::System::Pipes::CreatePipe;
        let _turn = STDERR_SWAP
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let (mut read, mut write) = (std::ptr::null_mut(), std::ptr::null_mut());
        // SAFETY: the handles are this test's own; the original standard error is put back.
        unsafe {
            assert_ne!(CreatePipe(&mut read, &mut write, std::ptr::null(), 0), 0);
            CloseHandle(read);
            let saved = GetStdHandle(STD_ERROR_HANDLE);
            SetStdHandle(STD_ERROR_HANDLE, write);
            let wrote = std::io::Write::write_all(&mut std::io::stderr(), b"x\n");
            stderr!("a late warning of the app");
            SetStdHandle(STD_ERROR_HANDLE, saved);
            CloseHandle(write);
            assert!(wrote.is_err(), "the pipe was not broken");
        }
    }

    /// Under libtest's capture `eprintln!` writes into the capture, never to the pipe, so the test
    /// above could not tell a macro that went back to it. The source can: no line of the runtime
    /// code of this crate may use the printing macros that panic (those in `headless` are the
    /// trace of a run that has a terminal by design, and are `stderr!` too).
    #[test]
    fn no_runtime_line_of_this_crate_uses_a_print_macro_that_panics() {
        fn walk(dir: &std::path::Path, found: &mut Vec<String>) {
            for entry in std::fs::read_dir(dir).expect("a source folder") {
                let path = entry.expect("an entry").path();
                if path.is_dir() {
                    walk(&path, found);
                } else if path.extension().is_some_and(|e| e == "rs") && !path.ends_with("tests.rs")
                {
                    let text = std::fs::read_to_string(&path).expect("a source file");
                    let runtime = text.split("#[cfg(test)]").next().unwrap_or("");
                    for (n, line) in runtime.lines().enumerate() {
                        let code = line.trim_start();
                        let doc = code.starts_with("//");
                        if !doc
                            && ["eprintln!(", "eprint!(", "println!(", "print!("]
                                .iter()
                                .any(|m| code.contains(m))
                        {
                            found.push(format!("{}:{}", path.display(), n + 1));
                        }
                    }
                }
            }
        }
        let mut found = Vec::new();
        walk(
            &std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src"),
            &mut found,
        );
        assert!(found.is_empty(), "panicking print macros at {found:?}");
    }

    /// The file a page made for its child: it is there, empty and plain, and it is not made.
    #[test]
    fn only_an_existing_empty_plain_file_takes_standard_error() {
        let dir = std::env::temp_dir().join(format!("verve-stderr-file-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("a folder");
        let missing = dir.join("missing.log");
        assert!(open_empty_file(&missing).is_err());
        assert!(!missing.exists(), "the file was made");
        let full = dir.join("full.log");
        std::fs::write(&full, "x").expect("a file");
        assert!(open_empty_file(&full).is_err());
        assert_eq!(
            std::fs::read(&full).expect("kept"),
            b"x",
            "the file was emptied"
        );
        assert!(open_empty_file(&dir).is_err());
        let empty = dir.join("empty.log");
        std::fs::write(&empty, "").expect("a file");
        assert!(open_empty_file(&empty).is_ok());
        // A second name for the same file is a hard link: refused, as is the first name.
        let linked = dir.join("linked.log");
        std::fs::hard_link(&empty, &linked).expect("a hard link");
        assert!(open_empty_file(&linked).is_err());
        assert!(open_empty_file(&empty).is_err());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    #[cfg(windows)]
    fn standard_error_can_be_pointed_at_a_file() {
        use windows_sys::Win32::System::Console::{GetStdHandle, STD_ERROR_HANDLE, SetStdHandle};
        let _turn = STDERR_SWAP
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let path = std::env::temp_dir().join(format!("verve-stderr-{}.log", std::process::id()));
        std::fs::write(&path, "").expect("an empty file");
        // SAFETY: the original standard error is put back before the test ends.
        let saved = unsafe { GetStdHandle(STD_ERROR_HANDLE) };
        redirect_stderr(&path).expect("a file");
        stderr!("said by the app");
        // SAFETY: as above.
        unsafe { SetStdHandle(STD_ERROR_HANDLE, saved) };
        let said = std::fs::read_to_string(&path).expect("the file");
        assert!(said.contains("said by the app"), "{said}");
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn the_filter_reads_names_levels_and_all() {
        let filter = Filter::parse("ipc, load=debug,bogus,asar=loud");
        let level = |c: Category| filter.0[c as usize];
        assert_eq!(level(Category::Ipc), Severity::Info as u8);
        assert_eq!(level(Category::Load), Severity::Debug as u8);
        assert_eq!(level(Category::Asar), 0);
        assert_eq!(level(Category::Console), 0);
        let all = Filter::parse("all=warn,shell=trace");
        assert_eq!(all.0[Category::Perf as usize], Severity::Warn as u8);
        assert_eq!(all.0[Category::Shell as usize], Severity::Trace as u8);
    }

    #[test]
    fn a_category_shows_its_level_and_those_above() {
        let log = Log::to_memory(Filter::parse("ipc=warn,load=debug"));
        assert!(log.enabled(Category::Ipc, Severity::Error));
        assert!(log.enabled(Category::Ipc, Severity::Warn));
        assert!(!log.enabled(Category::Ipc, Severity::Info));
        assert!(log.enabled(Category::Load, Severity::Info));
        assert!(!log.enabled(Category::Load, Severity::Trace));
        assert!(!log.enabled(Category::Shell, Severity::Error));
    }

    #[test]
    fn a_diagnostic_line_names_its_category_and_a_closed_one_is_not_formatted() {
        let log = Log::to_memory(Filter::parse("ipc"));
        let mut formatted = 0;
        let mut count = || {
            formatted += 1;
            formatted
        };
        diag!(log, Ipc, Info, "send {}", count());
        diag!(log, Load, Info, "load {}", count());
        diag!(log, Ipc, Warn, "late {}", count());
        assert_eq!(
            log.written(),
            "[verve:ipc] send 1\n[verve:ipc:warn] late 2\n"
        );
    }

    #[test]
    fn colour_follows_force_color_then_no_color_then_the_terminal() {
        assert!(wants_color(None, None, true));
        assert!(!wants_color(None, None, false));
        assert!(!wants_color(None, Some("1"), true));
        assert!(!wants_color(None, Some(""), true));
        assert!(wants_color(Some("1"), Some("1"), false));
        assert!(!wants_color(Some("0"), None, true));
        assert!(!wants_color(Some("false"), None, true));
        assert!(wants_color(Some(""), None, false));
    }

    #[test]
    fn logging_is_on_for_any_value_the_variable_is_set_to() {
        assert!(enabled_by(Some("1")));
        assert!(enabled_by(Some("file")));
        assert!(enabled_by(Some("0")));
        assert!(enabled_by(Some("false")));
        assert!(!enabled_by(Some("")));
        assert!(!enabled_by(None));
    }

    #[test]
    fn a_console_line_names_the_page_and_the_place_and_colours_by_level() {
        let log = Log::with(Filter::default(), Sink::Memory(Mutex::default()), true);
        log.console_line(2, Level::Warn, ("file:///C:/app/page.html", 4), "careful");
        log.console_line(2, Level::Log, ("file:///C:/app/page.html", 5), "plain");
        log.console_line(3, Level::Error, ("", 0), "no place");
        assert_eq!(
            log.written(),
            "\x1b[33m[renderer:2 page.html:4] careful\x1b[0m\n\
             [renderer:2 page.html:5] plain\n\
             \x1b[31m[renderer:3] no place\x1b[0m\n"
        );
    }
}
