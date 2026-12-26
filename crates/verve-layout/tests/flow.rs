//! Consolidated layout flow, geometry, inline, text, images, and controls tests.

mod common;

#[path = "flow/controls.rs"]
mod controls;
#[path = "flow/deferred_layout.rs"]
mod deferred_layout;
#[path = "flow/geometry.rs"]
mod geometry;
#[path = "flow/images.rs"]
mod images;
#[path = "flow/inline.rs"]
mod inline;
#[path = "flow/logical.rs"]
mod logical;
#[path = "flow/markers.rs"]
mod markers;
#[path = "flow/pseudo_boxes.rs"]
mod pseudo_boxes;
#[path = "flow/scrollbar_gutters.rs"]
mod scrollbar_gutters;
#[path = "flow/text_paint.rs"]
mod text_paint;
