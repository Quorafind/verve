//! Names the phase a thread is in, for the memory trace's counting allocator (`alloc-trace` of
//! `crates/verve-electron`): what the thread allocates while a [`scope`] is open is counted under
//! its tag. Nothing else reads it; setting it is one write to a thread-local.

use std::cell::Cell;
use std::sync::atomic::{AtomicBool, Ordering};

/// The tags, by number: what the allocator's report calls each.
pub const NAMES: [&str; 11] = [
    "script",
    "cascade",
    "tree",
    "settle",
    "place_list",
    "images",
    "shape",
    "parse",
    "props",
    "taffy",
    "ifc",
];

/// Scripts, the DOM they build, and everything not under another tag.
pub const SCRIPT: u8 = 0;
/// The cascade: computed styles.
pub const CASCADE: u8 = 1;
/// Layout's box tree.
pub const TREE: u8 = 2;
/// Layout's solving (the box tree's taffy tree and inline formatting).
pub const SETTLE: u8 = 3;
/// Layout's places, chunks and the display list.
pub const PLACE_LIST: u8 = 4;
/// The HTML parser building nodes (`innerHTML`, a document).
pub const PARSE: u8 = 7;
/// Layout reading a box's properties (the box's own style, paint and taffy style).
pub const PROPS: u8 = 8;
/// Layout making the taffy nodes.
pub const TAFFY: u8 = 9;
/// Layout reading a block's inline content and shaping it (`Ifc`).
pub const IFC: u8 = 10;
/// Pictures.
pub const IMAGES: u8 = 5;
/// Shaping text.
pub const SHAPE: u8 = 6;

static SEEN: [AtomicBool; NAMES.len()] = [const { AtomicBool::new(false) }; NAMES.len()];

/// Whether a [`scope`] of `tag` has ever been opened: the memory trace says it, to show that the
/// phase is on the path the program takes.
#[must_use]
pub fn seen(tag: usize) -> bool {
    SEEN.get(tag)
        .is_some_and(|seen| seen.load(Ordering::Relaxed))
}

thread_local! {
    static TAG: Cell<u8> = const { Cell::new(0) };
}

/// The tag this thread allocates under now.
#[must_use]
pub fn current() -> u8 {
    TAG.try_with(Cell::get).unwrap_or(0)
}

/// Puts the tag back to what it was when dropped.
pub struct Scope(u8);

/// Allocations of this thread are counted under `tag` until the result is dropped.
#[must_use]
pub fn scope(tag: u8) -> Scope {
    if let Some(seen) = SEEN.get(usize::from(tag))
        && !seen.load(Ordering::Relaxed)
    {
        seen.store(true, Ordering::Relaxed);
    }
    Scope(TAG.try_with(|cell| cell.replace(tag)).unwrap_or(0))
}

impl Drop for Scope {
    fn drop(&mut self) {
        let _ = TAG.try_with(|cell| cell.set(self.0));
    }
}
