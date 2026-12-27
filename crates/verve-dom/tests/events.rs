//! Consolidated DOM editing, input, IME, selection, clipboard, drag, and form control tests.

mod common;

#[path = "events/clipboard.rs"]
mod clipboard;
#[path = "events/context_menu.rs"]
mod context_menu;
#[path = "events/drag.rs"]
mod drag;
#[path = "events/editing.rs"]
mod editing;
#[path = "events/editors.rs"]
mod editors;
#[path = "events/file_input.rs"]
mod file_input;
#[path = "events/form_data.rs"]
mod form_data;
#[path = "events/ime.rs"]
mod ime;
#[path = "events/input.rs"]
mod input;
#[path = "events/picker.rs"]
mod picker;
#[path = "events/select.rs"]
mod select;
#[path = "events/selection.rs"]
mod selection;
