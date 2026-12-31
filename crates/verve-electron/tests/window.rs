//! Consolidated Electron system APIs, menu, devtools, inspector, forms, geometry, and input tests.

mod support;

#[path = "window/devtools.rs"]
mod devtools;
#[path = "window/forms.rs"]
mod forms;
#[path = "window/geometry.rs"]
mod geometry;
#[path = "window/images.rs"]
mod images;
#[path = "window/input.rs"]
mod input;
#[path = "window/inspector.rs"]
mod inspector;
#[path = "window/js_profile.rs"]
mod js_profile;
#[cfg(target_os = "macos")]
#[path = "window/mac.rs"]
mod mac;
#[path = "window/menu.rs"]
mod menu;
#[path = "window/pseudo_hit.rs"]
mod pseudo_hit;
#[path = "window/scroll_bench.rs"]
mod scroll_bench;
#[path = "window/system_a.rs"]
mod system_a;
