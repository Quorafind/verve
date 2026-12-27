//! Opt-in diagnostics & attribution bridge for `verve-console`.
//!
//! When `VERVE_CONSOLE_LOG=<path>` is set (either directly, via `verve-browser --console`, or by
//! `verve-console --launch`), this module records structured JSONL events and runs a lightweight
//! background watchdog thread that detects:
//! - isolate stalls (`>= 250 ms` inside a single phase), and
//! - sudden process memory spikes (`>= 150 MB` within `500 ms`).
//!
//! On any stall or memory spike, the watchdog requests an immediate JavaScript stack sample via
//! Bushtit's `SampleHandle` and classifies blame cleanly:
//! - **`PAGE`**: new JS stack samples arrive (the page's script is busy/looping/allocating) ->
//!   emits the exact sampled JS stack (`func @ url:line:col [T0/T1/T2]`);
//! - **`BROWSER`**: no JS safe-point is reached (the isolate thread is blocked inside native
//!   Rust/engine code such as CSS animation, cascade, layout, media, or GC) -> emits the exact
//!   engine phase, URL, elapsed duration, and process memory delta.
//!
//! When `VERVE_CONSOLE_LOG` is unset, every hook short-circuits on a single relaxed atomic load
//! with zero heap allocations and zero background threads.

use std::collections::VecDeque;
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::{Duration, Instant};

use verve::Level;
use verve::boa_engine::vm::{JsProfile, SampleHandle};

/// Maximum number of recent diagnostic/console entries kept in memory for the embedded DevTools panel.
const MAX_RING_ENTRIES: usize = 500;

/// Minimum single-phase dwell time before the watchdog flags a stall.
const STALL_THRESHOLD_MS: u64 = 250;
/// Repeat reporting cadence while a single stall stays stuck.
const STALL_REPEAT_MS: u64 = 1000;
/// Minimum private memory jump within one watchdog window (~400–600 ms) to flag a spike.
const MEM_SPIKE_THRESHOLD_BYTES: i64 = 150 * 1024 * 1024;
/// Watchdog poll cadence (low overhead, fast enough to catch sub-second hangs & OOM bursts).
const WATCHDOG_INTERVAL: Duration = Duration::from_millis(200);
/// Wait window after requesting a JS stack sample so running JS hits its next safe-point.
const SAMPLE_WAIT: Duration = Duration::from_millis(25);

/// Execution phase of a browser tab isolate, used for zero-cost lock-free watchdog attribution.
#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    Idle = 0,
    /// Executing JS timers, workers, or microtasks.
    JsTimer = 1,
    /// Pumping DOM/script loads (network response + script compilation/evaluation).
    JsLoad = 2,
    /// Running `Document::frame` (CSS animations, `requestAnimationFrame`, layout observers).
    Frame = 3,
    /// Dispatching user input (`click`, `keydown`, `wheel`, `drag`) and JS event handlers.
    Input = 4,
    /// Computing styles, box layout, display list, or image synchronization.
    BrowserLayout = 5,
    /// Pumping native media decoding / MSE commands.
    BrowserMedia = 6,
    /// Running GC sweep, detached-DOM reclamation, or background hibernation.
    BrowserSweep = 7,
    /// Publishing a rendered frame / syncing images & canvases to the UI shell.
    BrowserPublish = 8,
}

impl Phase {
    fn from_u8(raw: u8) -> Self {
        match raw {
            1 => Self::JsTimer,
            2 => Self::JsLoad,
            3 => Self::Frame,
            4 => Self::Input,
            5 => Self::BrowserLayout,
            6 => Self::BrowserMedia,
            7 => Self::BrowserSweep,
            8 => Self::BrowserPublish,
            _ => Self::Idle,
        }
    }

    /// Stable machine-readable phase identifier written into JSONL diagnostics.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::JsTimer => "js::timers_and_microtasks",
            Self::JsLoad => "dom::pump_loads",
            Self::Frame => "dom::frame_or_animation",
            Self::Input => "dom::input_dispatch",
            Self::BrowserLayout => "browser::layout",
            Self::BrowserMedia => "browser::media",
            Self::BrowserSweep => "browser::gc_sweep",
            Self::BrowserPublish => "browser::publish",
        }
    }

    /// Whether entering this phase normally executes user JavaScript.
    fn can_run_js(self) -> bool {
        matches!(
            self,
            Self::JsTimer | Self::JsLoad | Self::Frame | Self::Input
        )
    }
}

/// Blame classification surfaced directly in `verve-console`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verdict {
    /// Attribution points to the Verve Browser engine (native Rust, layout, animation, media, GC).
    Browser,
    /// Attribution points to web page code (JS loop, uncaught exception, console error, slow script).
    Page,
    /// Neutral lifecycle or informational telemetry.
    Info,
}

impl Verdict {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Browser => "BROWSER",
            Self::Page => "PAGE",
            Self::Info => "INFO",
        }
    }
}

/// Per-tab lock-free phase state monitored by the background watchdog.
pub struct TabWatch {
    tab_id: u64,
    local: Mutex<Weak<LocalConsole>>,
    phase: AtomicU8,
    entered_ms: AtomicU64,
    last_reported_enter_ms: AtomicU64,
    last_report_at_ms: AtomicU64,
    url: Mutex<String>,
    sample: SampleHandle,
    profile: JsProfile,
    alive: AtomicBool,
}

impl TabWatch {
    pub(crate) fn route_to(&self, local: Weak<LocalConsole>) {
        if let Ok(mut slot) = self.local.lock() {
            *slot = local;
        }
    }

    pub(crate) fn local(&self) -> Option<Arc<LocalConsole>> {
        self.local.lock().ok()?.upgrade()
    }

    /// Updates the current document URL reported alongside stall/console events.
    pub fn set_url(&self, url: &str) {
        if let Ok(mut guard) = self.url.lock()
            && *guard != url
        {
            guard.clear();
            guard.push_str(url);
        }
    }

    /// Enters `phase` and returns an RAII guard restoring the previous phase on drop.
    #[inline]
    pub fn enter(self: &Arc<Self>, phase: Phase) -> PhaseGuard {
        let prev_phase = self.phase.swap(phase as u8, Ordering::AcqRel);
        let prev_entered = self.entered_ms.swap(elapsed_ms(), Ordering::Release);
        PhaseGuard {
            watch: Arc::clone(self),
            prev_phase,
            prev_entered,
        }
    }

    /// Marks this tab's isolate as retired so the watchdog removes it on its next sweep.
    pub fn retire(&self) {
        self.phase.store(Phase::Idle as u8, Ordering::Release);
        self.alive.store(false, Ordering::Release);
    }

    /// Returns a cloned snapshot of this tab's last committed URL.
    pub fn url_snapshot_public(&self) -> String {
        self.url_snapshot()
    }

    fn url_snapshot(&self) -> String {
        self.url.lock().map(|g| g.clone()).unwrap_or_default()
    }
}

/// Enters `phase` on `watch` when diagnostics are attached; no-op (`None`) otherwise.
#[inline]
pub fn enter(watch: &Option<Arc<TabWatch>>, phase: Phase) -> Option<PhaseGuard> {
    watch.as_ref().map(|w| w.enter(phase))
}

/// Restores a [`TabWatch`]'s enclosing [`Phase`] when a scoped operation completes.
pub struct PhaseGuard {
    watch: Arc<TabWatch>,
    prev_phase: u8,
    prev_entered: u64,
}

impl Drop for PhaseGuard {
    #[inline]
    fn drop(&mut self) {
        self.watch.phase.store(self.prev_phase, Ordering::Release);
        self.watch
            .entered_ms
            .store(self.prev_entered, Ordering::Release);
    }
}

/// One structured diagnostic or console entry stored in the in-memory ring buffer.
#[derive(Clone, Debug)]
pub struct DiagEntry {
    pub seq: u64,
    pub ts_ms: u64,
    pub verdict: Verdict,
    pub kind: String,
    pub tab_id: u64,
    pub phase: String,
    pub url: String,
    pub message: String,
    pub stack: Vec<String>,
    pub elapsed_ms: Option<u64>,
    pub mem_mb: Option<f64>,
}

#[derive(Default)]
struct DiagRing {
    entries: VecDeque<DiagEntry>,
    next_seq: u64,
    browser_count: usize,
    page_count: usize,
}

impl DiagRing {
    fn push(&mut self, mut entry: DiagEntry) {
        self.next_seq = self.next_seq.wrapping_add(1);
        entry.seq = self.next_seq;
        match entry.verdict {
            Verdict::Browser => self.browser_count += 1,
            Verdict::Page => self.page_count += 1,
            Verdict::Info => {}
        }
        if self.entries.len() >= MAX_RING_ENTRIES {
            self.entries.pop_front();
        }
        self.entries.push_back(entry);
    }

    fn snapshot(&self) -> (u64, usize, usize, Vec<DiagEntry>) {
        (
            self.next_seq,
            self.browser_count,
            self.page_count,
            self.entries.iter().cloned().collect(),
        )
    }

    fn clear(&mut self) {
        self.entries.clear();
        self.browser_count = 0;
        self.page_count = 0;
        self.next_seq = self.next_seq.wrapping_add(1);
    }
}

/// 一个窗口在一次 Profile 激活期间独占的日志。来源仅由宿主在会话上绑定，
/// 不能按可重复的标签编号或 URL 推断。页面只持弱引用，切换后不再投递给新面板。
pub struct LocalConsole {
    ring: Mutex<DiagRing>,
    seq: AtomicU64,
    wake: async_channel::Sender<()>,
}

impl LocalConsole {
    pub fn open(wake: async_channel::Sender<()>) -> Arc<Self> {
        ensure_hub(None, false);
        Arc::new(Self::new(wake))
    }

    fn new(wake: async_channel::Sender<()>) -> Self {
        Self {
            ring: Mutex::default(),
            seq: AtomicU64::new(0),
            wake,
        }
    }

    fn update(&self, change: impl FnOnce(&mut DiagRing)) {
        if let Ok(mut ring) = self.ring.lock() {
            change(&mut ring);
            self.seq.store(ring.next_seq, Ordering::Release);
        }
        let _ = self.wake.try_send(());
    }

    pub fn latest_seq(&self) -> u64 {
        self.seq.load(Ordering::Acquire)
    }

    pub fn snapshot(&self) -> (u64, usize, usize, Vec<DiagEntry>) {
        self.ring
            .lock()
            .map(|ring| ring.snapshot())
            .unwrap_or_default()
    }

    pub fn clear(&self) {
        self.update(DiagRing::clear);
    }

    pub fn emit_repl(&self, verdict: Verdict, kind: &str, tab_id: u64, url: &str, message: &str) {
        emit_event(
            Some(self),
            verdict,
            kind,
            tab_id,
            url,
            "devtools::repl",
            message,
            &[],
            None,
            None,
        );
    }
}

struct DiagHub {
    started: Instant,
    log_path: Option<PathBuf>,
    writer: Mutex<Option<File>>,
    tabs: Mutex<Vec<Arc<TabWatch>>>,
    ring: Mutex<DiagRing>,
    ring_seq: AtomicU64,
    ui_wake: Mutex<Option<async_channel::Sender<()>>>,
}

static ENABLED: AtomicBool = AtomicBool::new(false);
// 只有原有的进程级诊断入口需要全局环。单独打开本机面板不会留存其他窗口的数据。
static GLOBAL_CAPTURE: AtomicBool = AtomicBool::new(false);
static HUB: OnceLock<Arc<DiagHub>> = OnceLock::new();

/// Returns whether the `verve-console` diagnostics stream is active in this process.
#[inline]
pub fn enabled() -> bool {
    ENABLED.load(Ordering::Relaxed)
}

fn ensure_hub(file: Option<(PathBuf, File)>, global: bool) -> Arc<DiagHub> {
    if global {
        GLOBAL_CAPTURE.store(true, Ordering::Release);
    }
    if let Some(hub) = HUB.get() {
        if let Some((_path, f)) = file
            && let Ok(mut guard) = hub.writer.lock()
            && guard.is_none()
        {
            *guard = Some(f);
        }
        return Arc::clone(hub);
    }
    let (log_path, writer) = match file {
        Some((p, f)) => (Some(p), Some(f)),
        None => (None, None),
    };
    let hub = Arc::new(DiagHub {
        started: Instant::now(),
        log_path,
        writer: Mutex::new(writer),
        tabs: Mutex::new(Vec::new()),
        ring: Mutex::new(DiagRing::default()),
        ring_seq: AtomicU64::new(0),
        ui_wake: Mutex::new(None),
    });
    if HUB.set(Arc::clone(&hub)).is_ok() {
        ENABLED.store(true, Ordering::Release);
        spawn_watchdog(Arc::clone(&hub));
        emit_event(
            None,
            Verdict::Info,
            "session_start",
            0,
            "",
            "browser",
            &format!(
                "verve-browser pid={} diagnostics attached",
                std::process::id()
            ),
            &[],
            None,
            None,
        );
    }
    HUB.get().map(Arc::clone).unwrap_or(hub)
}

/// Initializes diagnostics if `VERVE_CONSOLE_LOG` is set (or `explicit_path` is provided).
/// Returns the active JSONL log path when enabled.
pub fn init(explicit_path: Option<PathBuf>) -> Option<PathBuf> {
    if let Some(hub) = HUB.get()
        && let Some(path) = &hub.log_path
    {
        return Some(path.clone());
    }
    let path = explicit_path.or_else(|| {
        std::env::var_os("VERVE_CONSOLE_LOG")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
    })?;
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        let _ = std::fs::create_dir_all(parent);
    }
    let file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .ok()?;
    let _ = ensure_hub(Some((path.clone(), file)), true);
    Some(path)
}

/// Activates in-memory diagnostics on demand (for the `Ctrl+Shift+I` embedded DevTools panel)
/// without writing any file to disk, and registers the GPUI wake channel for live updates.
pub fn enable_in_memory(wake: async_channel::Sender<()>) {
    let hub = ensure_hub(None, true);
    if let Ok(mut guard) = hub.ui_wake.lock() {
        *guard = Some(wake);
    }
}

/// Updates or detaches the GPUI wake channel notified when new diagnostic/console entries arrive.
pub fn set_ui_wake(wake: Option<async_channel::Sender<()>>) {
    if let Some(hub) = HUB.get()
        && let Ok(mut guard) = hub.ui_wake.lock()
    {
        *guard = wake;
    }
}

/// Returns the monotonically increasing sequence number of the in-memory ring buffer.
#[inline]
pub fn latest_seq() -> u64 {
    HUB.get()
        .map_or(0, |hub| hub.ring_seq.load(Ordering::Acquire))
}

/// Returns `(latest_seq, browser_verdict_count, page_verdict_count, entries)` from the ring buffer.
pub fn snapshot() -> (u64, usize, usize, Vec<DiagEntry>) {
    let Some(hub) = HUB.get() else {
        return (0, 0, 0, Vec::new());
    };
    let Ok(ring) = hub.ring.lock() else {
        return (0, 0, 0, Vec::new());
    };
    ring.snapshot()
}

/// Clears the in-memory console/diagnostic ring buffer (does not erase any JSONL file on disk).
pub fn clear_ring() {
    let Some(hub) = HUB.get() else {
        return;
    };
    if let Ok(mut ring) = hub.ring.lock() {
        ring.clear();
        hub.ring_seq.store(ring.next_seq, Ordering::Release);
    }
    notify_ui(hub);
}

/// Appends an interactive console input/output record into the live diagnostic stream.
pub fn emit_repl(verdict: Verdict, kind: &str, tab_id: u64, url: &str, message: &str) {
    let _ = ensure_hub(None, true);
    emit_event(
        None,
        verdict,
        kind,
        tab_id,
        url,
        "devtools::repl",
        message,
        &[],
        None,
        None,
    );
}

fn notify_ui(hub: &DiagHub) {
    if let Ok(guard) = hub.ui_wake.lock()
        && let Some(wake) = guard.as_ref()
    {
        let _ = wake.try_send(());
    }
}

/// Allocates a fresh log path in the OS temporary directory for `verve-browser --console`.
pub fn default_log_path() -> PathBuf {
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    std::env::temp_dir().join(format!("verve-console-{}-{ts}.jsonl", std::process::id()))
}

/// Registers a tab's runtime with the watchdog when diagnostics are active; returns `None` when
/// diagnostics are disabled (zero overhead in normal browsing).
pub fn register_tab(
    tab_id: u64,
    initial_url: &str,
    runtime: &mut verve::Runtime,
) -> Option<Arc<TabWatch>> {
    if !enabled() {
        return None;
    }
    let hub = HUB.get()?;
    let context = runtime.context();
    let sample = context.sample_handle();
    let profile = context.start_js_profile();
    let watch = Arc::new(TabWatch {
        tab_id,
        local: Mutex::default(),
        phase: AtomicU8::new(Phase::Idle as u8),
        entered_ms: AtomicU64::new(elapsed_ms()),
        last_reported_enter_ms: AtomicU64::new(u64::MAX),
        last_report_at_ms: AtomicU64::new(0),
        url: Mutex::new(initial_url.to_owned()),
        sample,
        profile,
        alive: AtomicBool::new(true),
    });
    if let Ok(mut tabs) = hub.tabs.lock() {
        tabs.retain(|t| t.alive.load(Ordering::Relaxed));
        tabs.push(Arc::clone(&watch));
    }
    Some(watch)
}

/// Emits a page `console.*` or uncaught exception event into the diagnostics stream.
pub fn emit_console(
    tab_id: u64,
    url: &str,
    level: Level,
    message: &str,
    pos: Option<&verve::SourcePos>,
) {
    emit_console_to(None, tab_id, url, level, message, pos)
}

pub(crate) fn emit_console_to(
    local: Option<&LocalConsole>,
    tab_id: u64,
    url: &str,
    level: Level,
    message: &str,
    pos: Option<&verve::SourcePos>,
) {
    if !enabled() {
        return;
    }
    let (verdict, kind) = match level {
        Level::Error => (Verdict::Page, "console_error"),
        Level::Warn => (Verdict::Page, "console_warn"),
        Level::Info => (Verdict::Info, "console_info"),
        Level::Log | Level::Debug => (Verdict::Info, "console_log"),
    };
    let mut stack = Vec::new();
    if let Some(pos) = pos {
        stack.push(format!("{}:{}:{}", pos.file, pos.line, pos.column));
    }
    // Extract embedded JS stack lines (`    at ...`) so `verve-console` renders them cleanly.
    let mut summary = String::new();
    for line in message.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("at ") && stack.len() < 16 {
            stack.push(trimmed.to_owned());
        } else if summary.is_empty() {
            summary.push_str(trimmed);
        } else if summary.len() < 320 {
            summary.push(' ');
            summary.push_str(trimmed);
        }
    }
    emit_event(
        local,
        verdict,
        kind,
        tab_id,
        url,
        "page::console",
        &summary,
        &stack,
        None,
        None,
    );
}

/// Emits a navigation/load failure with heuristic blame (`PAGE` for HTTP/network errors, `BROWSER`
/// for internal engine failures).
pub fn emit_load_failed(tab_id: u64, url: &str, code: i32, description: &str) {
    emit_load_failed_to(None, tab_id, url, code, description)
}

pub(crate) fn emit_load_failed_to(
    local: Option<&LocalConsole>,
    tab_id: u64,
    url: &str,
    code: i32,
    description: &str,
) {
    if !enabled() {
        return;
    }
    let verdict = if description.starts_with("ERR_INTERNAL") {
        Verdict::Browser
    } else {
        Verdict::Page
    };
    emit_event(
        local,
        verdict,
        "load_failed",
        tab_id,
        url,
        "net::load",
        &format!("code={code} {description}"),
        &[],
        None,
        None,
    );
}

/// Emits a browser tab lifecycle/memory event (e.g. discard, close, hibernation).
pub fn emit_lifecycle(tab_id: u64, url: &str, kind: &str, detail: &str) {
    if !enabled() {
        return;
    }
    let mem_mb = process_private_bytes().map(|b| b as f64 / 1_048_576.0);
    emit_event(
        None,
        Verdict::Info,
        kind,
        tab_id,
        url,
        "browser::lifecycle",
        detail,
        &[],
        None,
        mem_mb,
    );
}

/// 仅在有显式进程级订阅时，才把记录继续交给全局环和原来的文件写入路径。
fn route_entry(local: Option<&LocalConsole>, global: bool, entry: DiagEntry) -> Option<DiagEntry> {
    if let Some(local) = local {
        if !global {
            local.update(|ring| ring.push(entry));
            return None;
        }
        local.update(|ring| ring.push(entry.clone()));
    }
    global.then_some(entry)
}

#[allow(clippy::too_many_arguments)]
fn emit_event(
    local: Option<&LocalConsole>,
    verdict: Verdict,
    kind: &str,
    tab_id: u64,
    url: &str,
    phase: &str,
    message: &str,
    stack: &[String],
    elapsed_stall_ms: Option<u64>,
    mem_mb: Option<f64>,
) {
    let Some(hub) = HUB.get() else {
        return;
    };
    let global = GLOBAL_CAPTURE.load(Ordering::Acquire);
    if !global && local.is_none() {
        return;
    }
    let ts_ms = hub.started.elapsed().as_millis() as u64;
    let entry = DiagEntry {
        seq: 0,
        ts_ms,
        verdict,
        kind: kind.to_owned(),
        tab_id,
        phase: phase.to_owned(),
        url: url.to_owned(),
        message: message.to_owned(),
        stack: stack.to_vec(),
        elapsed_ms: elapsed_stall_ms,
        mem_mb,
    };
    let Some(entry) = route_entry(local, global, entry) else {
        return;
    };
    if let Ok(mut ring) = hub.ring.lock() {
        ring.push(entry);
        hub.ring_seq.store(ring.next_seq, Ordering::Release);
    }
    notify_ui(hub);

    if let Ok(mut guard) = hub.writer.lock()
        && let Some(file) = guard.as_mut()
    {
        let line = format_jsonl_event(
            ts_ms,
            verdict,
            kind,
            tab_id,
            url,
            phase,
            message,
            stack,
            elapsed_stall_ms,
            mem_mb,
        );
        let _ = file.write_all(line.as_bytes());
        let _ = file.flush();
    }
}

#[allow(clippy::too_many_arguments)]
fn format_jsonl_event(
    ts_ms: u64,
    verdict: Verdict,
    kind: &str,
    tab_id: u64,
    url: &str,
    phase: &str,
    message: &str,
    stack: &[String],
    elapsed_stall_ms: Option<u64>,
    mem_mb: Option<f64>,
) -> String {
    let mut line = String::with_capacity(256 + message.len());
    line.push_str("{\"ts_ms\":");
    line.push_str(&ts_ms.to_string());
    line.push_str(",\"verdict\":\"");
    line.push_str(verdict.as_str());
    line.push_str("\",\"kind\":\"");
    push_json_escaped(&mut line, kind);
    line.push_str("\",\"tab\":");
    line.push_str(&tab_id.to_string());
    line.push_str(",\"phase\":\"");
    push_json_escaped(&mut line, phase);
    line.push_str("\",\"url\":\"");
    push_json_escaped(&mut line, url);
    line.push_str("\",\"msg\":\"");
    push_json_escaped(&mut line, message);
    line.push('"');
    if let Some(ms) = elapsed_stall_ms {
        line.push_str(",\"elapsed_ms\":");
        line.push_str(&ms.to_string());
    }
    if let Some(mb) = mem_mb {
        line.push_str(&format!(",\"mem_mb\":{mb:.1}"));
    }
    if !stack.is_empty() {
        line.push_str(",\"stack\":[");
        for (i, frame) in stack.iter().enumerate() {
            if i > 0 {
                line.push(',');
            }
            line.push('"');
            push_json_escaped(&mut line, frame);
            line.push('"');
        }
        line.push(']');
    }
    line.push_str("}\n");
    line
}

fn elapsed_ms() -> u64 {
    HUB.get()
        .map_or(0, |hub| hub.started.elapsed().as_millis() as u64)
}

fn spawn_watchdog(hub: Arc<DiagHub>) {
    let _ = std::thread::Builder::new()
        .name("verve-diag-watchdog".into())
        .spawn(move || {
            let mut prev_mem = process_private_bytes().unwrap_or(0) as i64;
            let mut prev_mem_at = Instant::now();
            loop {
                std::thread::sleep(WATCHDOG_INTERVAL);
                watchdog_tick(&hub, &mut prev_mem, &mut prev_mem_at);
            }
        });
}

fn watchdog_tick(hub: &DiagHub, prev_mem: &mut i64, prev_mem_at: &mut Instant) {
    let now_ms = hub.started.elapsed().as_millis() as u64;
    let cur_mem = process_private_bytes().unwrap_or(0) as i64;
    let mut mem_spike_mb: Option<f64> = None;
    if prev_mem_at.elapsed() >= Duration::from_millis(400) {
        let delta = cur_mem - *prev_mem;
        if delta >= MEM_SPIKE_THRESHOLD_BYTES {
            mem_spike_mb = Some(delta as f64 / 1_048_576.0);
        }
        *prev_mem = cur_mem;
        *prev_mem_at = Instant::now();
    }

    let tabs: Vec<Arc<TabWatch>> = {
        let Ok(mut guard) = hub.tabs.lock() else {
            return;
        };
        guard.retain(|t| t.alive.load(Ordering::Relaxed));
        guard.clone()
    };

    let mut attributed_spike = false;
    for tab in &tabs {
        if inspect_tab_stall(tab, now_ms, cur_mem, mem_spike_mb) {
            attributed_spike = true;
        }
    }

    if let Some(delta_mb) = mem_spike_mb
        && !attributed_spike
    {
        emit_event(
            None,
            Verdict::Browser,
            "mem_spike",
            0,
            "",
            "browser::host_or_gpu",
            &format!(
                "process private memory jumped +{delta_mb:.1}MB while all tab isolates were idle (likely UI/GPU/media/allocator)"
            ),
            &[],
            None,
            Some(cur_mem as f64 / 1_048_576.0),
        );
    }
}

fn inspect_tab_stall(tab: &TabWatch, now_ms: u64, cur_mem: i64, mem_spike_mb: Option<f64>) -> bool {
    let phase = Phase::from_u8(tab.phase.load(Ordering::Acquire));
    if phase == Phase::Idle {
        return false;
    }
    let entered = tab.entered_ms.load(Ordering::Acquire);
    let dwell = now_ms.saturating_sub(entered);
    let is_stall = dwell >= STALL_THRESHOLD_MS;
    if !is_stall && mem_spike_mb.is_none() {
        return false;
    }
    let prev_enter = tab.last_reported_enter_ms.load(Ordering::Relaxed);
    let prev_at = tab.last_report_at_ms.load(Ordering::Relaxed);
    if is_stall && prev_enter == entered && now_ms.saturating_sub(prev_at) < STALL_REPEAT_MS {
        return false;
    }

    let (verdict, stack, mut msg) = classify_active_tab(tab, phase);
    tab.last_reported_enter_ms.store(entered, Ordering::Relaxed);
    tab.last_report_at_ms.store(now_ms, Ordering::Relaxed);

    let kind = match (is_stall, mem_spike_mb) {
        (true, Some(_)) => "stall_and_mem_spike",
        (true, None) => "stall",
        (false, Some(_)) => "mem_spike",
        (false, None) => "probe",
    };
    if let Some(delta_mb) = mem_spike_mb {
        msg.push_str(&format!(" (mem_delta=+{delta_mb:.1}MB)"));
    }
    let url = tab.url_snapshot();
    emit_event(
        tab.local().as_deref(),
        verdict,
        kind,
        tab.tab_id,
        &url,
        phase.as_str(),
        &msg,
        &stack,
        Some(dwell),
        Some(cur_mem as f64 / 1_048_576.0),
    );
    true
}

/// Requests an immediate JS stack sample from `tab` and decides whether the stall/spike is caused
/// by web page JavaScript (`Verdict::Page`) or Verve Browser native code (`Verdict::Browser`).
fn classify_active_tab(tab: &TabWatch, phase: Phase) -> (Verdict, Vec<String>, String) {
    if !phase.can_run_js() {
        return (
            Verdict::Browser,
            vec![format!(
                "native phase `{}` (no JS executing)",
                phase.as_str()
            )],
            format!(
                "isolate blocked in browser native phase `{}`",
                phase.as_str()
            ),
        );
    }
    let before = tab.profile.snapshot();
    tab.sample.request();
    std::thread::sleep(SAMPLE_WAIT);
    let after = tab.profile.snapshot();

    if after.samples > before.samples {
        // Diff the snapshot counts to pull out the hottest freshly sampled JS stack.
        let mut before_map = std::collections::HashMap::with_capacity(before.stacks.len());
        for (stack, count) in &before.stacks {
            let labels: Vec<&str> = stack
                .iter()
                .filter_map(|&idx| before.labels.get(idx as usize).map(Box::as_ref))
                .collect();
            before_map.insert(labels, *count);
        }
        let mut hottest: Option<(u64, Vec<String>)> = None;
        for (stack, count) in &after.stacks {
            let labels: Vec<&str> = stack
                .iter()
                .filter_map(|&idx| after.labels.get(idx as usize).map(Box::as_ref))
                .collect();
            let prev = before_map.get(&labels).copied().unwrap_or(0);
            let delta = count.saturating_sub(prev);
            if delta > 0 && hottest.as_ref().is_none_or(|(best, _)| delta > *best) {
                hottest = Some((
                    delta,
                    labels
                        .into_iter()
                        .rev()
                        .take(16)
                        .map(str::to_owned)
                        .collect(),
                ));
            }
        }
        let frames = hottest.map(|(_, f)| f).unwrap_or_default();
        return (
            Verdict::Page,
            frames,
            format!("page JavaScript running hot inside `{}`", phase.as_str()),
        );
    }

    // No JS safe-point was hit during `SAMPLE_WAIT`: the isolate is stuck inside a native Rust
    // browser routine invoked from this phase (e.g. CSS animation, layout, HTML/CSS parser, host API).
    (
        Verdict::Browser,
        vec![format!(
            "native engine routine inside `{}` (JS safe-point unreachable)",
            phase.as_str()
        )],
        format!(
            "isolate stalled inside browser native engine during `{}` (no JS progress)",
            phase.as_str()
        ),
    )
}

/// Returns the current process's private committed memory in megabytes (Windows), or `None`
/// on platforms without an inline counter.
pub fn process_private_mb() -> Option<f64> {
    process_private_bytes().map(|b| b as f64 / 1_048_576.0)
}

/// Launches the sibling `verve-console` helper executable in a dedicated console window following
/// `log_path` (and optionally displaying the active CLI control endpoint `ctl_path`).
pub fn spawn_console_helper(log_path: &Path, ctl_path: Option<&Path>) -> bool {
    let Ok(exe) = std::env::current_exe() else {
        return false;
    };
    let helper_name = if cfg!(windows) {
        "verve-console.exe"
    } else {
        "verve-console"
    };
    let helper = exe.with_file_name(helper_name);
    if !helper.exists() {
        return false;
    }
    let mut cmd = std::process::Command::new(&helper);
    cmd.arg("--follow")
        .arg(log_path)
        .arg("--parent-pid")
        .arg(std::process::id().to_string());
    if let Some(ctl) = ctl_path {
        cmd.arg("--ctl-info").arg(ctl);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt as _;
        const CREATE_NEW_CONSOLE: u32 = 0x0000_0010;
        cmd.creation_flags(CREATE_NEW_CONSOLE);
    }
    cmd.spawn().is_ok()
}

fn push_json_escaped(out: &mut String, s: &str) {
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                out.push_str(&format!("\\u{:04x}", c as u32));
            }
            c => out.push(c),
        }
    }
}

#[cfg(windows)]
fn process_private_bytes() -> Option<u64> {
    #[repr(C)]
    #[allow(non_snake_case)]
    struct ProcessMemoryCountersEx {
        cb: u32,
        PageFaultCount: u32,
        PeakWorkingSetSize: usize,
        WorkingSetSize: usize,
        QuotaPeakPagedPoolUsage: usize,
        QuotaPagedPoolUsage: usize,
        QuotaPeakNonPagedPoolUsage: usize,
        QuotaNonPagedPoolUsage: usize,
        PagefileUsage: usize,
        PeakPagefileUsage: usize,
        PrivateUsage: usize,
    }

    #[link(name = "psapi")]
    unsafe extern "system" {
        fn GetProcessMemoryInfo(
            process: *mut core::ffi::c_void,
            counters: *mut ProcessMemoryCountersEx,
            cb: u32,
        ) -> i32;
    }

    unsafe extern "system" {
        fn GetCurrentProcess() -> *mut core::ffi::c_void;
    }

    let mut counters = ProcessMemoryCountersEx {
        cb: std::mem::size_of::<ProcessMemoryCountersEx>() as u32,
        PageFaultCount: 0,
        PeakWorkingSetSize: 0,
        WorkingSetSize: 0,
        QuotaPeakPagedPoolUsage: 0,
        QuotaPagedPoolUsage: 0,
        QuotaPeakNonPagedPoolUsage: 0,
        QuotaNonPagedPoolUsage: 0,
        PagefileUsage: 0,
        PeakPagefileUsage: 0,
        PrivateUsage: 0,
    };
    // SAFETY: `GetCurrentProcess()` returns the valid pseudo-handle for this process and `counters`
    // matches Win32 `PROCESS_MEMORY_COUNTERS_EX`.
    let ok = unsafe { GetProcessMemoryInfo(GetCurrentProcess(), &mut counters, counters.cb) };
    (ok != 0).then_some(counters.PrivateUsage as u64)
}

#[cfg(not(windows))]
fn process_private_bytes() -> Option<u64> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scoped_logs_never_route_by_tab_number_and_clear_independently() {
        let (wake_a, rx_a) = async_channel::bounded(1);
        let (wake_b, rx_b) = async_channel::bounded(1);
        let a = Arc::new(LocalConsole::new(wake_a));
        let b = Arc::new(LocalConsole::new(wake_b));
        let old = Arc::downgrade(&a);
        let send = |target: &Weak<LocalConsole>, text: &str, global: bool| {
            route_entry(
                target.upgrade().as_deref(),
                global,
                DiagEntry {
                    seq: 0,
                    ts_ms: 1,
                    verdict: Verdict::Page,
                    kind: "console_error".into(),
                    tab_id: 1,
                    phase: "page::console".into(),
                    url: "about:blank".into(),
                    message: text.into(),
                    stack: vec![],
                    elapsed_ms: None,
                    mem_mb: None,
                },
            )
        };
        assert!(send(&old, "private", false).is_none());
        assert!(send(&Weak::new(), "little", false).is_none());
        assert!(rx_a.try_recv().is_ok());
        assert!(rx_b.try_recv().is_err());
        assert_eq!(b.latest_seq(), 0);
        assert_eq!(
            send(&Arc::downgrade(&b), "current", true).unwrap().message,
            "current"
        );
        a.clear();
        assert!(a.snapshot().3.is_empty());
        drop(a);
        assert!(send(&old, "delayed", false).is_none());
        let (seq, _, pages, entries) = b.snapshot();
        assert_eq!((seq, pages, entries.len()), (1, 1, 1));
        assert_eq!(entries[0].message, "current");
    }

    #[test]
    fn phase_guard_restores_nested_phases() {
        let mut rt = verve::Runtime::new();
        let ctx = rt.context();
        let watch = Arc::new(TabWatch {
            tab_id: 7,
            local: Mutex::default(),
            phase: AtomicU8::new(Phase::Idle as u8),
            entered_ms: AtomicU64::new(0),
            last_reported_enter_ms: AtomicU64::new(u64::MAX),
            last_report_at_ms: AtomicU64::new(0),
            url: Mutex::new("https://example.com".into()),
            sample: ctx.sample_handle(),
            profile: ctx.start_js_profile(),
            alive: AtomicBool::new(true),
        });
        assert_eq!(
            Phase::from_u8(watch.phase.load(Ordering::Relaxed)),
            Phase::Idle
        );
        {
            let _outer = watch.enter(Phase::Frame);
            assert_eq!(
                Phase::from_u8(watch.phase.load(Ordering::Relaxed)),
                Phase::Frame
            );
            {
                let _inner = watch.enter(Phase::BrowserLayout);
                assert_eq!(
                    Phase::from_u8(watch.phase.load(Ordering::Relaxed)),
                    Phase::BrowserLayout
                );
            }
            assert_eq!(
                Phase::from_u8(watch.phase.load(Ordering::Relaxed)),
                Phase::Frame
            );
        }
        assert_eq!(
            Phase::from_u8(watch.phase.load(Ordering::Relaxed)),
            Phase::Idle
        );
    }

    #[test]
    fn json_escape_handles_control_and_quotes() {
        let mut buf = String::new();
        push_json_escaped(&mut buf, "a\"b\\c\nd\t\x01");
        assert_eq!(buf, "a\\\"b\\\\c\\nd\\t\\u0001");
    }
}
