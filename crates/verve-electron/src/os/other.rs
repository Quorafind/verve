//! The system's answers where Verve has none of its own yet: what a plain desktop in a light theme
//! would say.

use super::{Block, SystemColor};

pub(crate) fn cursor_position() -> (i32, i32) {
    (0, 0)
}

pub(crate) fn high_contrast() -> bool {
    false
}

pub(crate) fn inverted_colors() -> bool {
    false
}

pub(crate) fn reduced_transparency() -> bool {
    false
}

pub(crate) fn animations_enabled() -> bool {
    true
}

pub(crate) fn idle_seconds() -> u64 {
    0
}

pub(crate) fn screen_locked() -> bool {
    false
}

pub(crate) fn on_battery() -> bool {
    false
}

pub(crate) fn thermal_state() -> &'static str {
    "unknown"
}

pub(crate) fn keep_awake(_: &[Block]) {}

pub(crate) fn accent_color() -> String {
    String::new()
}

pub(crate) fn system_color(color: SystemColor, _dark: bool) -> String {
    let text = color.name().ends_with("text");
    (if text { "#000000FF" } else { "#FFFFFFFF" }).to_owned()
}

pub(crate) fn beep() {
    // A write that fails has nobody to tell.
    let _ = std::io::Write::write_all(&mut std::io::stderr(), b"\x07");
}

pub(crate) fn move_to_trash(_: &str) -> bool {
    false
}

/// No system box yet: the line on standard error is all there is.
pub(crate) fn error_box(_: &str, _: &str) {}
