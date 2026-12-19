//! Consolidated GPUI rendering, screenshot comparison, and text layout fixture tests.

mod support;

#[path = "render/boxes.rs"]
mod boxes;
#[path = "render/forms.rs"]
mod forms;
#[path = "render/images.rs"]
mod images;
#[path = "render/lists.rs"]
mod lists;
#[path = "render/lists_sizes.rs"]
mod lists_sizes;
#[path = "render/logical.rs"]
mod logical;
#[path = "render/masks.rs"]
mod masks;
#[path = "render/pseudo_boxes.rs"]
mod pseudo_boxes;
#[cfg(windows)]
#[path = "render/text.rs"]
mod text;
#[cfg(windows)]
#[path = "render/text_fixture.rs"]
mod text_fixture;
