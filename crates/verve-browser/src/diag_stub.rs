//! Zero-cost compile-time stubs for `diag` when the `devtools` feature is disabled.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use verve::Level;

#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    Idle = 0,
    JsTimer = 1,
    JsLoad = 2,
    Frame = 3,
    Input = 4,
    BrowserLayout = 5,
    BrowserMedia = 6,
    BrowserSweep = 7,
    BrowserPublish = 8,
}

pub struct TabWatch;

impl TabWatch {
    #[inline(always)]
    pub fn set_url(&self, _url: &str) {}

    #[inline(always)]
    pub fn retire(&self) {}

    #[inline(always)]
    pub fn url_snapshot_public(&self) -> String {
        String::new()
    }
}

pub struct PhaseGuard;

#[inline(always)]
pub fn enter(_watch: &Option<Arc<TabWatch>>, _phase: Phase) -> Option<PhaseGuard> {
    None
}

#[inline(always)]
pub fn enabled() -> bool {
    false
}

#[inline(always)]
pub fn init(_explicit_path: Option<PathBuf>) -> Option<PathBuf> {
    None
}

#[inline(always)]
pub fn default_log_path() -> PathBuf {
    PathBuf::new()
}

#[inline(always)]
pub fn register_tab(
    _tab_id: u64,
    _initial_url: &str,
    _runtime: &mut verve::Runtime,
) -> Option<Arc<TabWatch>> {
    None
}

#[inline(always)]
pub fn emit_console(
    _tab_id: u64,
    _url: &str,
    _level: Level,
    _message: &str,
    _pos: Option<&verve::SourcePos>,
) {
}

#[inline(always)]
pub fn emit_load_failed(_tab_id: u64, _url: &str, _code: i32, _description: &str) {}

#[inline(always)]
pub fn emit_lifecycle(_tab_id: u64, _url: &str, _kind: &str, _detail: &str) {}

#[inline(always)]
pub fn spawn_console_helper(_log_path: &Path, _ctl_path: Option<&Path>) -> bool {
    false
}

#[inline(always)]
pub fn process_private_mb() -> Option<f64> {
    None
}
