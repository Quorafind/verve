//! Per-phase totals of the cascade, for the benchmark (`tests/cascade_bench.rs`). Off unless
//! [`enable`] was called on this thread; a phase's guard then costs two clock reads, and off
//! it costs one thread-local read.

use std::cell::{Cell, RefCell};
use std::time::{Duration, Instant};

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
}

/// Every phase, in the order they are printed.
pub const PHASES: [Phase; 7] = [
    Phase::Matching,
    Phase::Inheritance,
    Phase::Declarations,
    Phase::Variables,
    Phase::Colors,
    Phase::FontAndMath,
    Phase::Absolutize,
];

thread_local! {
    static ON: Cell<bool> = const { Cell::new(false) };
    static TOTALS: RefCell<[Duration; 7]> = const { RefCell::new([Duration::ZERO; 7]) };
    static ELEMENTS: Cell<usize> = const { Cell::new(0) };
}

/// Starts (or stops) timing the phases on this thread.
pub fn enable(on: bool) {
    ON.with(|cell| cell.set(on));
}

/// The totals since the last call, and the number of elements styled, and starts again from 0.
pub fn take() -> ([Duration; 7], usize) {
    let totals = TOTALS.with(|totals| std::mem::take(&mut *totals.borrow_mut()));
    (totals, ELEMENTS.with(|count| count.replace(0)))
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
