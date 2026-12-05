//! The form controls a person works: text fields, file and colour pickers, drop-downs and list
//! boxes, ranges. Each module is what one control does with the pointer and the keyboard, on
//! [`Document`](crate::Document).

pub(crate) mod autofill;
pub(crate) mod field_click;
pub(crate) mod field_input;
pub(crate) mod field_undo;
pub(crate) mod file_input;
pub(crate) mod input_value;
pub(crate) mod list_box;
pub(crate) mod media_controls;
pub(crate) mod picker;
pub(crate) mod range_drag;
pub(crate) mod select_keys;
pub(crate) mod stepping;
pub(crate) mod text_selection;
pub(crate) mod validation;
