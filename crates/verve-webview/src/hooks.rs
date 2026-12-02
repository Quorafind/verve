//! Optional host telemetry and logging hooks for [`crate`].
//!
//! Embedders such as `verve-gpui` (Electron) can install tracing, memory-probe, and stderr hooks
//! once at startup without introducing a reverse dependency from `verve-webview` back onto
//! `verve-electron`. Embedders that do not install hooks pay only a relaxed `OnceLock` check.

use std::fmt::Arguments;
use std::sync::OnceLock;

/// Startup/layout text shaping milestones emitted by [`crate::GpuiMeasurer`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TextTrace {
    FirstResolve,
    ResolveDone,
    MetricsDone,
    ShapeStart,
    FirstShaped,
    LayoutFinished,
}

/// Optional periodic memory probe handle owned by a view's picture cache.
pub trait MemorySink {
    fn due(&self) -> bool;
    fn set(&self, fields: Vec<(&'static str, u64)>);
}

/// Process-wide optional hooks registered by the embedder.
pub struct Hooks {
    /// Called once per GPUI paint of a [`crate::DomView`].
    pub on_paint: fn(),
    /// Called at text shaping milestones inside [`crate::GpuiMeasurer`].
    pub on_text_trace: fn(TextTrace),
    /// Called when diagnostic modules (e.g. `VERVE_FRAME_STATS`) write a line to stderr.
    pub log_stderr: fn(Arguments<'_>),
    /// Returns whether memory probing is enabled at all.
    pub memory_enabled: fn() -> bool,
    /// Creates a named periodic memory sink when memory probing is enabled.
    pub make_memory_source: fn(String) -> Option<Box<dyn MemorySink>>,
}

static HOOKS: OnceLock<Hooks> = OnceLock::new();

/// Installs process-wide embedder hooks. Subsequent calls are ignored.
pub fn install(hooks: Hooks) {
    let _ = HOOKS.set(hooks);
}

pub(crate) fn on_paint() {
    if let Some(hooks) = HOOKS.get() {
        (hooks.on_paint)();
    }
}

pub(crate) fn mark_text_trace(point: TextTrace) {
    if let Some(hooks) = HOOKS.get() {
        (hooks.on_text_trace)(point);
    }
}

pub(crate) fn stderr_line(args: Arguments<'_>) {
    if let Some(hooks) = HOOKS.get() {
        (hooks.log_stderr)(args);
    } else {
        eprintln!("{args}");
    }
}

pub(crate) fn memory_enabled() -> bool {
    HOOKS.get().is_some_and(|hooks| (hooks.memory_enabled)())
}

pub(crate) fn make_memory_source(name: String) -> Option<Box<dyn MemorySink>> {
    HOOKS
        .get()
        .and_then(|hooks| (hooks.make_memory_source)(name))
}
