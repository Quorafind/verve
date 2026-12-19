//! Consolidated incremental layout regression tests.

mod common;

#[path = "incremental/core.rs"]
mod core;
#[path = "incremental/incremental_images.rs"]
mod incremental_images;
#[path = "incremental/incremental_lists.rs"]
mod incremental_lists;
#[path = "incremental/incremental_pseudo.rs"]
mod incremental_pseudo;
#[path = "incremental/incremental_subtree.rs"]
mod incremental_subtree;
