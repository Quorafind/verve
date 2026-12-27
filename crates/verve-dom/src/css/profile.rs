//! Per-phase totals of the cascade, for the benchmark (`tests/cascade_bench.rs`). Off unless
//! [`enable`] was called on this thread; a phase's guard then costs two clock reads, and off
//! it costs one thread-local read.

use std::cell::{Cell, RefCell};
use std::time::Duration;
use web_time::Instant;

/// The parts of working out one element's style.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(usize)]
pub enum Phase {
    /// Which rules reach the element, and in what order.
    Matching,
    /// Copying what the parent passes down.
    Inheritance,
    /// Applying the declarations, shorthands opened.
    Declarations,
    /// `var()` and custom properties.
    Variables,
    /// Colours to `rgb()`.
    Colors,
    /// The font's size and `calc()`/math functions.
    FontAndMath,
    /// `em`/`rem` lengths of what is inherited.
    Absolutize,
    /// The key of what an element shares with others like it, and finding it.
    SharedLookup,
    /// Making a style one of those already made (hash and compare).
    Interning,
    /// What the pass keeps for each node: the old style, the counters, the boxes, the children.
    Bookkeeping,
    /// The styles of the parts (`::before`) of the element.
    Parts,
    /// 追踪变化变量的实际读者。
    Dependencies,
    /// 仅替换继承变量的覆盖层。
    Rebase,
    /// 缩放时为局部样式更新准备祖先容器。
    Containers,
}

/// Every phase, in the order they are printed.
pub const PHASES: [Phase; 14] = [
    Phase::Matching,
    Phase::Inheritance,
    Phase::Declarations,
    Phase::Variables,
    Phase::Colors,
    Phase::FontAndMath,
    Phase::Absolutize,
    Phase::SharedLookup,
    Phase::Interning,
    Phase::Bookkeeping,
    Phase::Parts,
    Phase::Dependencies,
    Phase::Rebase,
    Phase::Containers,
];

/// Things counted, not timed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(usize)]
pub enum Counter {
    /// Rules (selectors) tried against an element.
    Candidates,
    /// Of them, the ones that matched.
    Matched,
}

/// Every counter, in the order they are printed.
pub const COUNTERS: [Counter; 2] = [Counter::Candidates, Counter::Matched];

thread_local! {
    static COUNTS: Cell<[usize; 2]> = const { Cell::new([0; 2]) };
    static ON: Cell<bool> = const { Cell::new(false) };
    static TOTALS: RefCell<[Duration; PHASES.len()]> = const { RefCell::new([Duration::ZERO; PHASES.len()]) };
    static ELEMENTS: Cell<usize> = const { Cell::new(0) };
}

/// Starts (or stops) timing the phases on this thread.
pub fn enable(on: bool) {
    ON.with(|cell| cell.set(on));
}

pub(super) fn is_enabled() -> bool {
    ON.with(Cell::get)
}

/// The totals since the last call, and the number of elements styled, and starts again from 0.
pub fn take() -> ([Duration; PHASES.len()], usize) {
    let totals = TOTALS.with(|totals| std::mem::take(&mut *totals.borrow_mut()));
    (totals, ELEMENTS.with(|count| count.replace(0)))
}

/// What was counted since the last call.
pub fn take_counts() -> [usize; 2] {
    COUNTS.with(Cell::take)
}

pub(super) fn count(counter: Counter, by: usize) {
    if ON.with(Cell::get) {
        COUNTS.with(|counts| {
            let mut now = counts.get();
            now[counter as usize] += by;
            counts.set(now);
        });
    }
}

pub(super) fn element() {
    if ON.with(Cell::get) {
        ELEMENTS.with(|count| count.set(count.get() + 1));
    }
}

/// Adds the time from its making to its drop to `phase`.
pub(super) struct Timer(Option<(Phase, Instant)>);

pub(super) fn time(phase: Phase) -> Timer {
    Timer(ON.with(Cell::get).then(|| (phase, Instant::now())))
}

impl Drop for Timer {
    fn drop(&mut self) {
        if let Some((phase, start)) = self.0 {
            let spent = start.elapsed();
            TOTALS.with(|totals| totals.borrow_mut()[phase as usize] += spent);
        }
    }
}
