//! Zero-cost compile-time stubs for `ctl` when the `devtools` feature is disabled.

use std::path::{Path, PathBuf};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ControlCommand {}

pub struct ControlRequest;

#[inline(always)]
pub fn default_control_path() -> PathBuf {
    PathBuf::new()
}

#[inline(always)]
pub fn init(_explicit_path: Option<PathBuf>) -> Option<PathBuf> {
    None
}

#[inline(always)]
pub fn attach_window(
    _wake_tx: async_channel::Sender<()>,
) -> Option<async_channel::Receiver<ControlRequest>> {
    None
}

#[inline(always)]
pub fn cleanup() {}

#[inline(always)]
pub fn active_file() -> Option<&'static Path> {
    None
}
