//! Consolidated core DOM tree, shadow, observers, custom elements, and XML tests.

mod common;

#[path = "dom/arena.rs"]
mod arena;
#[path = "dom/basics.rs"]
mod basics;
#[path = "dom/collections.rs"]
mod collections;
#[path = "dom/custom_elements.rs"]
mod custom_elements;
#[path = "dom/extend.rs"]
mod extend;
#[path = "dom/inner_text.rs"]
mod inner_text;
#[path = "dom/isolate.rs"]
mod isolate;
#[path = "dom/layout_provider.rs"]
mod layout_provider;
#[path = "dom/observers.rs"]
mod observers;
#[path = "dom/popover.rs"]
mod popover;
#[path = "dom/reflection.rs"]
mod reflection;
#[path = "dom/shadow.rs"]
mod shadow;
#[path = "dom/verve_globals.rs"]
mod verve_globals;
#[path = "dom/xml.rs"]
mod xml;
