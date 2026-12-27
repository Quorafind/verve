//! Scoped integration tests for `verve-browser`:
//! multi-tab lifecycle & discard recovery, URL policy & disallowed scheme blocking,
//! renderer sandbox purity, and history/discard policy edge cases.

#[path = "browser/discard_history.rs"]
mod discard_history;
#[cfg(feature = "gpui")]
#[path = "browser/remote_fonts.rs"]
mod remote_fonts;
#[path = "browser/sandbox.rs"]
mod sandbox;
#[path = "browser/shell.rs"]
mod shell;
#[path = "browser/tabs_lifecycle.rs"]
mod tabs_lifecycle;
#[path = "browser/url_policy.rs"]
mod url_policy;
