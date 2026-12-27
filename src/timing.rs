//! What `VERVE_TRACE_STARTUP` times inside the engine: each script's compile and run, and where a
//! thread's time goes (`docs/electron/perf.md`, P46).
//!
//! The host turns it on with [`enable`]; off, every entry point is one relaxed atomic read and a
//! branch. The accounts are exclusive: a span's own time leaves out the spans that ended inside
//! it, so the accounts of a thread add up to at most its wall time.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use web_time::Instant;

static ON: AtomicBool = AtomicBool::new(false);
static SINK: OnceLock<fn(&ScriptRun)> = OnceLock::new();
static TICK: OnceLock<fn()> = OnceLock::new();
/// What the main process's thread has read: count, bytes, microseconds.
static MAIN_FILES: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];

/// Turns the timing on; `sink` is handed each script's line.
pub fn enable(sink: fn(&ScriptRun)) {
    if SINK.set(sink).is_ok() {
        ON.store(true, Ordering::Release);
    }
}

/// `tick` is called on a thread that asked with [`tick_at`], when a span ends after the time.
pub fn set_tick(tick: fn()) {
    let _ = TICK.set(tick);
}

/// Asks for the tick once a span ends after `at`, on this thread.
pub fn tick_at(at: Instant) {
    TICK_AT.set(Some(at));
}

/// Marks what forces the style and layout that follow, until it drops. The outermost one counts.
pub struct Cause;

/// The forcing read is at `at` (the caller of a `#[track_caller]` function).
pub fn cause_at(at: &'static std::panic::Location<'static>) -> Option<Cause> {
    set_cause(Some((at.file(), at.line())))
}

/// The forcing read is called `name`.
pub fn cause_named(name: &'static str) -> Option<Cause> {
    set_cause(Some((name, 0)))
}

fn set_cause(cause: Option<(&'static str, u32)>) -> Option<Cause> {
    (enabled() && CAUSE.get().is_none()).then(|| {
        CAUSE.set(cause);
        Cause
    })
}

impl Drop for Cause {
    fn drop(&mut self) {
        CAUSE.set(None);
    }
}

/// Whether the timing is on.
#[inline]
pub fn enabled() -> bool {
    ON.load(Ordering::Relaxed)
}

/// What a thread's time is spent on.
#[derive(Clone, Copy)]
pub enum Account {
    /// A script's body, run from its top level.
    Script,
    /// Parsing and compiling, or reading the code cache.
    Compile,
    /// Timer callbacks.
    Timers,
    /// Microtasks.
    Micro,
    /// Event listeners.
    Events,
    /// `requestAnimationFrame` callbacks.
    Frames,
    /// The rest of a turn: the host's own work (parsing HTML, loads, bindings).
    Turn,
    StyleForced,
    StyleFrame,
    LayoutForced,
    LayoutFrame,
    /// Waiting for the main process's answer to `sendSync`, by channel.
    Ipc,
    /// Reading a file.
    File,
    /// Waiting for a job or a timer.
    Idle,
}

const COUNT: usize = 14;
/// The names of the accounts in the trace, in [`Account`]'s order.
pub const NAMES: [&str; COUNT] = [
    "script",
    "compile",
    "timers",
    "micro",
    "events",
    "frames",
    "turn",
    "style_forced",
    "style_frame",
    "layout_forced",
    "layout_frame",
    "ipc",
    "file",
    "idle",
];

/// Things counted besides time.
#[derive(Clone, Copy)]
pub enum Counter {
    /// Nodes a restyle took as changed, and as restyled.
    StyleDirty,
    StyleRestyled,
    /// Restyles of the whole document.
    StyleFull,
    /// Boxes laid out, and layouts that rebuilt the box tree.
    LayoutNodes,
    LayoutFull,
    ShapedRuns,
    TimersFired,
    FramesFired,
}

/// The names of the counters in the trace, in [`Counter`]'s order.
pub const COUNTERS: [&str; 8] = [
    "style_dirty",
    "style_restyled",
    "style_full",
    "layout_nodes",
    "layout_full",
    "shaped_runs",
    "timers_fired",
    "frames_fired",
];

/// Adds `n` to a counter.
#[inline]
pub fn count(counter: Counter, n: usize) {
    if enabled() {
        LOCAL.with(|l| l.borrow_mut().acc.counts[counter as usize] += n as u64);
    }
}

/// 样式刷新内部各阶段的耗时，属于 style 计时的一部分，不与外层累计相加。
#[derive(Clone, Default)]
pub struct StylePasses {
    pub passes: usize,
    pub dirty: usize,
    pub visited: usize,
    pub changed: usize,
    pub refresh_us: u64,
    pub diff_us: u64,
    pub animations_us: u64,
}

/// 仅追踪时调用。区分整页刷新和增量刷新，包含检查过但最终样式未改变的节点。
pub fn record_style_pass(
    full: bool,
    dirty: usize,
    visited: usize,
    changed: usize,
    elapsed: [std::time::Duration; 3],
) {
    LOCAL.with(|local| {
        let mut local = local.borrow_mut();
        let bucket = if full {
            &mut local.acc.full_style
        } else {
            &mut local.acc.incremental_style
        };
        bucket.passes += 1;
        bucket.dirty += dirty;
        bucket.visited += visited;
        bucket.changed += changed;
        bucket.refresh_us += elapsed[0].as_micros() as u64;
        bucket.diff_us += elapsed[1].as_micros() as u64;
        bucket.animations_us += elapsed[2].as_micros() as u64;
    });
}

/// A thread's accounts since [`reset`].
#[derive(Clone, Default)]
pub struct Accounts {
    /// Exclusive microseconds and spans of each account.
    pub us: [u64; COUNT],
    pub n: [u64; COUNT],
    pub file_bytes: u64,
    pub counts: [u64; 8],
    pub full_style: StylePasses,
    pub incremental_style: StylePasses,
    /// Forced style and layout by what forced it: spans and own microseconds.
    pub forced: Vec<(String, [u64; 2])>,
    /// Calls of `with_dom`, the way the page's bindings reach the document.
    pub host_calls: u64,
    /// Collections the thread's collector ran.
    pub gc: u64,
    /// Wall microseconds.
    pub wall_us: u64,
    /// For each `sendSync` channel: calls, total and slowest microseconds.
    pub ipc: Vec<(String, [u64; 3])>,
    /// The slowest file reads: path and microseconds.
    pub slow_files: Vec<(String, u64)>,
    /// The main process's reads: count, bytes, microseconds.
    pub main_files: [u64; 3],
}

struct Local {
    acc: Accounts,
    base: Instant,
    gc_base: u64,
}

thread_local! {
    static LOCAL: RefCell<Local> = RefCell::new(Local {
        acc: Accounts::default(),
        base: Instant::now(),
        gc_base: 0,
    });
    /// The microseconds of the spans that ended inside the one running.
    static CHILD: Cell<u64> = const { Cell::new(0) };
    /// How many spans of script, timers, microtasks or events are running.
    static JS: Cell<u32> = const { Cell::new(0) };
    static HOST: Cell<u64> = const { Cell::new(0) };
    /// What a script is asking for that forces style or layout: a name, or a source line.
    static CAUSE: Cell<Option<(&'static str, u32)>> = const { Cell::new(None) };
    /// When the host's tick is next due on this thread.
    static TICK_AT: Cell<Option<Instant>> = const { Cell::new(None) };
    static MAIN: Cell<bool> = const { Cell::new(false) };
    static CACHE: Cell<&'static str> = const { Cell::new("off") };
    /// The last compile: microseconds and what the code cache did.
    static COMPILED: Cell<(u64, &'static str)> = const { Cell::new((0, "off")) };
    /// Compiles of CommonJS wrappers waiting for their run.
    static KEPT: RefCell<HashMap<PathBuf, (u64, &'static str)>> = RefCell::new(HashMap::new());
}

/// Starts this thread's accounts from nothing, now.
pub fn reset() {
    if !enabled() {
        return;
    }
    let gc_base = boa_engine::heap::collection_epoch();
    LOCAL.with(|l| {
        *l.borrow_mut() = Local {
            acc: Accounts::default(),
            base: Instant::now(),
            gc_base,
        }
    });
    HOST.set(0);
}

/// Says this thread is the main process's: its file reads are counted for everyone.
pub fn set_main() {
    MAIN.set(true);
}

/// This thread's accounts since [`reset`].
pub fn snapshot() -> Accounts {
    let (mut acc, base, gc_base) = LOCAL.with(|l| {
        let l = l.borrow();
        (l.acc.clone(), l.base, l.gc_base)
    });
    acc.wall_us = base.elapsed().as_micros() as u64;
    acc.gc = boa_engine::heap::collection_epoch().saturating_sub(gc_base);
    acc.host_calls = HOST.get();
    acc.main_files = std::array::from_fn(|i| MAIN_FILES[i].load(Ordering::Relaxed));
    acc
}

/// One call of the page's way into the document.
#[inline]
pub fn host_call() {
    if enabled() {
        HOST.set(HOST.get() + 1);
    }
}

/// A stretch of time that counts for an account when it drops.
pub struct Span {
    account: Account,
    began: Instant,
    saved: u64,
    name: Option<String>,
    bytes: u64,
    done: bool,
    cause: Option<(&'static str, u32)>,
}

fn begin(account: Account, name: Option<String>) -> Span {
    if matches!(
        account,
        Account::Script | Account::Timers | Account::Micro | Account::Events | Account::Frames
    ) {
        JS.set(JS.get() + 1);
    }
    Span {
        account,
        began: Instant::now(),
        saved: CHILD.replace(0),
        name,
        bytes: 0,
        done: false,
        cause: matches!(account, Account::StyleForced | Account::LayoutForced)
            .then(|| CAUSE.get())
            .flatten(),
    }
}

/// Times `account` until the span drops.
#[inline]
pub fn span(account: Account) -> Option<Span> {
    enabled().then(|| begin(account, None))
}

/// [`span`] of a named stretch (a channel, a path), the name made only when the timing is on.
#[inline]
pub fn named(account: Account, name: impl FnOnce() -> String) -> Option<Span> {
    enabled().then(|| begin(account, Some(name())))
}

/// Style recalculation: forced when a script, a timer or a listener is running, a frame's otherwise.
#[inline]
pub fn style() -> Option<Span> {
    let forced = JS.get() > 0;
    span(if forced {
        Account::StyleForced
    } else {
        Account::StyleFrame
    })
}

/// Layout, forced or a frame's as [`style`].
#[inline]
pub fn layout() -> Option<Span> {
    let forced = JS.get() > 0;
    span(if forced {
        Account::LayoutForced
    } else {
        Account::LayoutFrame
    })
}

impl Span {
    /// The bytes a read of a file brought.
    pub fn bytes(&mut self, bytes: usize) {
        self.bytes = bytes as u64;
    }

    /// Ends the span: its microseconds, and its own without the spans inside it.
    fn end(&mut self) -> (u64, u64) {
        if std::mem::replace(&mut self.done, true) {
            return (0, 0);
        }
        let total = self.began.elapsed().as_micros() as u64;
        let own = total.saturating_sub(CHILD.replace(self.saved + total));
        if matches!(
            self.account,
            Account::Script | Account::Timers | Account::Micro | Account::Events | Account::Frames
        ) {
            JS.set(JS.get() - 1);
        }
        let i = self.account as usize;
        LOCAL.with(|l| {
            let acc = &mut l.borrow_mut().acc;
            acc.us[i] += own;
            acc.n[i] += 1;
            match (self.account, self.name.take()) {
                (Account::Ipc, Some(name)) => {
                    let at = acc.ipc.iter().position(|(n, _)| *n == name);
                    let at = at.unwrap_or_else(|| {
                        acc.ipc.push((name, [0; 3]));
                        acc.ipc.len() - 1
                    });
                    let row = &mut acc.ipc[at].1;
                    (row[0], row[1], row[2]) = (row[0] + 1, row[1] + total, row[2].max(total));
                }
                (Account::StyleForced | Account::LayoutForced, _) => {
                    let what = match self.cause {
                        Some((name, 0)) => name.to_owned(),
                        Some((file, line)) => {
                            let file = file.rsplit(['/', '\\']).next().unwrap_or(file);
                            format!("{file}:{line}")
                        }
                        None => "other".to_owned(),
                    };
                    let kind = if matches!(self.account, Account::StyleForced) {
                        "style"
                    } else {
                        "layout"
                    };
                    let key = format!("{kind}:{what}");
                    let at = acc.forced.iter().position(|(k, _)| *k == key);
                    let at = at.unwrap_or_else(|| {
                        acc.forced.push((key, [0; 2]));
                        acc.forced.len() - 1
                    });
                    acc.forced[at].1[0] += 1;
                    acc.forced[at].1[1] += own;
                }
                (Account::File, name) => {
                    acc.file_bytes += self.bytes;
                    if let Some(name) = name {
                        acc.slow_files.push((name, total));
                        acc.slow_files.sort_by_key(|(_, us)| std::cmp::Reverse(*us));
                        acc.slow_files.truncate(3);
                    }
                }
                _ => {}
            }
        });
        if matches!(self.account, Account::File) && MAIN.get() {
            for (slot, add) in MAIN_FILES.iter().zip([1, self.bytes, total]) {
                slot.fetch_add(add, Ordering::Relaxed);
            }
        }
        if TICK_AT.get().is_some_and(|at| Instant::now() >= at) {
            TICK_AT.set(None);
            if let Some(tick) = TICK.get() {
                tick();
            }
        }
        (total, own)
    }
}

impl Drop for Span {
    fn drop(&mut self) {
        self.end();
    }
}

/// What a script line says.
pub struct ScriptRun<'a> {
    /// `classic`, `cjs`, `module` (its compile) or `module-run` (a graph's evaluation).
    pub kind: &'static str,
    pub url: &'a str,
    pub bytes: usize,
    /// What the code cache did: `hit`, `miss`, `refused` or `off`.
    pub cache: &'static str,
    pub compile_us: u64,
    /// The top-level run, nested requires and all.
    pub run_us: u64,
    /// The run without the compiles, reads and callbacks that ended inside it.
    pub self_us: u64,
    pub started: Instant,
}

fn report(run: &ScriptRun) {
    if let Some(sink) = SINK.get() {
        sink(run);
    }
}

/// A script being compiled and run, which says its line when it finishes.
pub struct Scope {
    kind: &'static str,
    url: String,
    bytes: usize,
    started: Instant,
    compile: Option<Span>,
    run: Option<Span>,
    compile_us: u64,
    cache: &'static str,
}

/// Begins a script of `kind`.
pub fn scope(kind: &'static str, url: impl FnOnce() -> String, bytes: usize) -> Option<Scope> {
    enabled().then(|| Scope {
        kind,
        url: url(),
        bytes,
        started: Instant::now(),
        compile: None,
        run: None,
        compile_us: 0,
        cache: "off",
    })
}

impl Scope {
    /// The script is being parsed and compiled, without the code cache.
    pub fn compiling(&mut self) {
        self.compile = Some(begin(Account::Compile, None));
    }

    /// Compiling is over: running.
    pub fn compiled(&mut self, cache: &'static str) {
        self.compile_us = self.compile.take().map_or(0, |mut s| s.end().0);
        self.start_run(cache);
    }

    /// The script was compiled before, by `compile_end`; the compile span is not this one's.
    pub fn compiled_before(&mut self, path: &Path) {
        let (us, cache) = KEPT
            .with(|k| k.borrow_mut().remove(path))
            .unwrap_or_else(|| COMPILED.get());
        self.compile_us = us;
        self.start_run(cache);
    }

    /// There is nothing to compile here: the run begins (a module graph, whose modules say their own compiles).
    pub fn running(&mut self) {
        self.start_run("-");
    }

    /// The compile this thread did last was this script's.
    pub fn compiled_last(&mut self) {
        let (us, cache) = COMPILED.get();
        self.compile_us = us;
        self.start_run(cache);
    }

    fn start_run(&mut self, cache: &'static str) {
        self.cache = cache;
        self.run = Some(begin(Account::Script, None));
    }

    /// The run is over: the line.
    pub fn finish(mut self) {
        let (run_us, self_us) = self.run.take().map_or((0, 0), |mut s| s.end());
        report(&ScriptRun {
            kind: self.kind,
            url: &self.url,
            bytes: self.bytes,
            cache: self.cache,
            compile_us: self.compile_us,
            run_us,
            self_us,
            started: self.started,
        });
    }
}

/// Says what the code cache did for the compile that is under way.
#[inline]
pub fn note_cache(what: &'static str) {
    if enabled() {
        CACHE.set(what);
    }
}

/// A compile of the code cache's begins.
#[inline]
pub fn compile_begin() -> Option<(Span, Instant)> {
    enabled().then(|| {
        CACHE.set("off");
        (begin(Account::Compile, None), Instant::now())
    })
}

/// The compile ends; `module` says its line, as a module has no run of its own.
pub fn compile_end(timer: Option<(Span, Instant)>, module: Option<(&str, usize)>) {
    let Some((mut span, started)) = timer else {
        return;
    };
    let compile_us = span.end().0;
    let cache = CACHE.get();
    COMPILED.set((compile_us, cache));
    if let Some((url, bytes)) = module {
        report(&ScriptRun {
            kind: "module",
            url,
            bytes,
            cache,
            compile_us,
            run_us: 0,
            self_us: 0,
            started,
        });
    }
}

/// Keeps the last compile for the CommonJS module at `path`, run later.
pub fn keep_compiled(path: &Path) {
    if enabled() {
        KEPT.with(|k| k.borrow_mut().insert(path.to_path_buf(), COMPILED.get()));
    }
}
