//! Boa's **`boa_gc`** crate implements a garbage collector.
//!
//! # Crate Overview
//! **`boa_gc`** is a mark-sweep garbage collector that implements a [`Trace`] and [`Finalize`] trait
//! for garbage collected values.
#![doc = include_str!("../ABOUT.md")]
#![doc(
    html_logo_url = "https://raw.githubusercontent.com/boa-dev/boa/main/assets/logo_black.svg",
    html_favicon_url = "https://raw.githubusercontent.com/boa-dev/boa/main/assets/logo_black.svg"
)]
#![cfg_attr(not(test), forbid(clippy::unwrap_used))]
#![allow(
    clippy::module_name_repetitions,
    clippy::redundant_pub_crate,
    clippy::let_unit_value
)]

extern crate self as boa_gc;

mod cell;
mod pointers;
mod trace;

pub(crate) mod internals;

use internals::{EphemeronBox, ErasedEphemeronBox, ErasedWeakMapBox, WeakMapBox};
use pointers::{NonTraceable, RawWeakMap};
use std::{
    cell::{Cell, RefCell},
    mem,
    ptr::NonNull,
    sync::atomic::{AtomicUsize, Ordering},
};

pub use crate::trace::{Finalize, Trace, Tracer};
pub use boa_macros::{Finalize, Trace};
pub use cell::{GcRef, GcRefCell, GcRefMut};
pub use internals::GcBox;
pub use pointers::{Ephemeron, Gc, GcErased, WeakGc, WeakMap};

/// The layout facts and counters a JIT reads from machine code. Not a stable interface: it is
/// for Boa's own JIT, which checks them against real values before it relies on them.
#[doc(hidden)]
pub mod raw {
    use super::{COLLECTIONS, Cell, GcBox, GcRefCell, Trace};

    /// A [`GcRefCell`]'s borrow flag when nothing borrows it.
    pub const BORROW_UNUSED: usize = super::cell::UNUSED;
    /// A [`GcRefCell`]'s borrow flag when it is borrowed mutably.
    pub const BORROW_WRITING: usize = super::cell::WRITING;

    /// The offset of the value in a [`GcBox<T>`], from the start of the allocation, which is
    /// where a `Gc<T>` points.
    #[must_use]
    pub const fn gc_box_value_offset<T: Trace + 'static>() -> usize {
        GcBox::<T>::value_offset()
    }

    /// The offset of a [`GcRefCell<T>`]'s borrow flag (a `usize`).
    #[must_use]
    pub const fn ref_cell_flag_offset<T: 'static>() -> usize {
        GcRefCell::<T>::flag_offset()
    }

    /// The offset of a [`GcRefCell<T>`]'s value.
    #[must_use]
    pub const fn ref_cell_value_offset<T: 'static>() -> usize {
        GcRefCell::<T>::value_offset()
    }

    /// The number of collections this thread has run, which goes up before any of them frees
    /// anything. An allocation's address is known to be that allocation's as long as the count
    /// has not changed since it was alive. The cell lives as long as the thread.
    #[must_use]
    pub fn collections() -> *const Cell<u64> {
        COLLECTIONS.with(std::ptr::from_ref)
    }
}

type GcErasedPointer = NonNull<GcBox<NonTraceable>>;
type EphemeronPointer = NonNull<dyn ErasedEphemeronBox>;
type ErasedWeakMapBoxPointer = NonNull<dyn ErasedWeakMapBox>;

thread_local!(static GC_DROPPING: Cell<bool> = const { Cell::new(false) });
// Collections run on this thread; what `raw::collections` points to.
thread_local!(static COLLECTIONS: Cell<u64> = const { Cell::new(0) });
thread_local!(static BOA_GC: RefCell<BoaGc> = RefCell::new(BoaGc {
    config: GcConfig::from_env(),
    runtime: GcRuntimeData::default(),
    strongs: Vec::default(),
    weaks: Vec::default(),
    weak_maps: Vec::default(),
    unfreed: Vec::default(),
}));

/// How many dead nodes an allocation frees, at most, of those a collection left unfreed.
const FREE_PER_ALLOCATION: usize = 32;

/// Stress mode controlling how frequently the garbage collector triggers collections.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum GcZeal {
    /// Normal threshold-based collection policy.
    #[default]
    Off,
    /// Trigger a collection on every allocation.
    Alloc,
    /// Trigger a collection at every safepoint (reserved for the moving heap).
    Safepoint,
    /// Trigger a full collection every `n` allocations (`n >= 1`).
    FullEvery(u32),
}

impl GcZeal {
    /// Parses a `BOA_GC_ZEAL` value (`off`, `alloc`, `safepoint`, or `full:<n>` with `n >= 1`).
    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        let trimmed = value.trim();
        if trimmed.eq_ignore_ascii_case("off") {
            return Some(Self::Off);
        }
        if trimmed.eq_ignore_ascii_case("alloc") {
            return Some(Self::Alloc);
        }
        if trimmed.eq_ignore_ascii_case("safepoint") {
            return Some(Self::Safepoint);
        }
        if let Some((prefix, count)) = trimmed.split_once(':')
            && prefix.eq_ignore_ascii_case("full")
            && let Ok(every) = count.parse::<u32>()
            && every >= 1
        {
            return Some(Self::FullEvery(every));
        }
        None
    }

    /// Reads the zeal mode from `BOA_GC_ZEAL`, falling back to [`GcZeal::Off`].
    #[must_use]
    pub fn from_env() -> Self {
        Self::from_lookup(|key| std::env::var(key).ok())
    }

    fn from_lookup<F>(lookup: F) -> Self
    where
        F: Fn(&str) -> Option<String>,
    {
        lookup("BOA_GC_ZEAL")
            .and_then(|value| Self::parse(&value))
            .unwrap_or_default()
    }
}

#[derive(Debug, Clone, Copy)]
struct GcConfig {
    /// The threshold at which the garbage collector will trigger a collection.
    threshold: usize,
    /// The percentage of used space at which the garbage collector will trigger a collection.
    used_space_percentage: usize,
    /// Stress mode controlling extra collections.
    zeal: GcZeal,
}

/// Initial allocation threshold before the first automatic collection (24 `MiB`).
const DEFAULT_THRESHOLD: usize = 24 * 1024 * 1024;
/// Target live-ratio percentage after collection: 50% gives a 2x heap growth factor.
const DEFAULT_USED_SPACE_PERCENTAGE: usize = 50;

// Setting the defaults to a 2x growth factor starting at 24 MiB avoids repeated full-heap
// mark-sweep pauses during application startup while still shrinking back after temporary spikes.
impl Default for GcConfig {
    fn default() -> Self {
        Self {
            threshold: DEFAULT_THRESHOLD,
            used_space_percentage: DEFAULT_USED_SPACE_PERCENTAGE,
            zeal: GcZeal::Off,
        }
    }
}

impl GcConfig {
    fn from_env() -> Self {
        Self {
            zeal: GcZeal::from_env(),
            ..Self::default()
        }
    }
}

#[derive(Default, Debug, Clone, Copy)]
struct GcRuntimeData {
    collections: usize,
    bytes_allocated: usize,
    alloc_count: u32,
    collecting: bool,
}

#[derive(Debug)]
struct BoaGc {
    config: GcConfig,
    runtime: GcRuntimeData,
    strongs: Vec<GcErasedPointer>,
    weaks: Vec<EphemeronPointer>,
    weak_maps: Vec<ErasedWeakMapBoxPointer>,
    /// Nodes a collection found dead and finalized but has not freed yet: freed a few at a time
    /// by later allocations, and all of them before the next collection. Nothing can reach them
    /// (they were unreachable, their finalizers have run, and every weak reference to them was
    /// cleared), so when their memory is returned changes nothing but when the cost is paid.
    unfreed: Vec<GcErasedPointer>,
}

impl Drop for BoaGc {
    fn drop(&mut self) {
        Collector::dump(self);
    }
}

// Whether or not the thread is currently in the sweep phase of garbage collection.
// During this phase, attempts to dereference a `Gc<T>` pointer will trigger a panic.
/// `DropGuard` flags whether the Collector is currently running `Collector::sweep()` or `Collector::dump()`
///
/// While the `DropGuard` is active, all `GcBox`s must not be dereferenced or accessed as it could cause Undefined Behavior
#[derive(Debug)]
struct DropGuard;

/// How many threads hold a [`DropGuard`]. While none does, no thread is dropping, and
/// [`finalizer_safe`] answers without reading its thread-local: it is asked on every drop of a
/// `Gc`, and a thread-local costs a call on some platforms.
static THREADS_DROPPING: AtomicUsize = AtomicUsize::new(0);

impl DropGuard {
    fn new() -> Self {
        // Counted before the flag is set, so this thread sees the count when it is dropping.
        THREADS_DROPPING.fetch_add(1, Ordering::Relaxed);
        GC_DROPPING.with(|dropping| dropping.set(true));
        Self
    }
}

impl Drop for DropGuard {
    fn drop(&mut self) {
        GC_DROPPING.with(|dropping| dropping.set(false));
        THREADS_DROPPING.fetch_sub(1, Ordering::Relaxed);
    }
}

/// Returns `true` if it is safe for a type to run [`Finalize::finalize`].
#[must_use]
#[inline]
pub fn finalizer_safe() -> bool {
    // A thread reads its own writes to the counter in order, so when this thread is dropping
    // the count is not zero and the thread-local decides.
    THREADS_DROPPING.load(Ordering::Relaxed) == 0 || GC_DROPPING.with(|dropping| !dropping.get())
}

/// The Allocator handles allocation of garbage collected values.
///
/// The allocator can trigger a garbage collection.
#[derive(Debug, Clone, Copy)]
struct Allocator;

impl Allocator {
    /// Allocate a new garbage collected value to the Garbage Collector's heap.
    fn alloc_gc<T: Trace>(value: GcBox<T>) -> NonNull<GcBox<T>> {
        let element_size = size_of_val::<GcBox<T>>(&value);
        BOA_GC.with(|st| {
            let mut gc = st.borrow_mut();

            Self::manage_state(&mut gc);
            // SAFETY: `unfreed` only holds nodes a collection found unreachable and finalized.
            unsafe { Collector::free_unfreed(&mut gc, FREE_PER_ALLOCATION) };
            // Safety: value cannot be a null pointer, since `Box` cannot return null pointers.
            let ptr = unsafe { NonNull::new_unchecked(Box::into_raw(Box::new(value))) };
            let erased: NonNull<GcBox<NonTraceable>> = ptr.cast();

            gc.strongs.push(erased);
            gc.runtime.bytes_allocated += element_size;

            ptr
        })
    }

    fn alloc_ephemeron<K: Trace + ?Sized, V: Trace>(
        value: EphemeronBox<K, V>,
    ) -> NonNull<EphemeronBox<K, V>> {
        let element_size = size_of_val::<EphemeronBox<K, V>>(&value);
        BOA_GC.with(|st| {
            let mut gc = st.borrow_mut();

            Self::manage_state(&mut gc);
            // SAFETY: `unfreed` only holds nodes a collection found unreachable and finalized.
            unsafe { Collector::free_unfreed(&mut gc, FREE_PER_ALLOCATION) };
            // Safety: value cannot be a null pointer, since `Box` cannot return null pointers.
            let ptr = unsafe { NonNull::new_unchecked(Box::into_raw(Box::new(value))) };
            let erased: NonNull<dyn ErasedEphemeronBox> = ptr;

            gc.weaks.push(erased);
            gc.runtime.bytes_allocated += element_size;

            ptr
        })
    }

    fn alloc_weak_map<K: Trace + ?Sized, V: Trace>() -> WeakMap<K, V> {
        let weak_map = WeakMap {
            inner: Gc::new(GcRefCell::new(RawWeakMap::new())),
        };
        let weak = WeakGc::new(&weak_map.inner);

        BOA_GC.with(|st| {
            let mut gc = st.borrow_mut();

            let weak_box = WeakMapBox { map: weak };

            // Safety: value cannot be a null pointer, since `Box` cannot return null pointers.
            let ptr = unsafe { NonNull::new_unchecked(Box::into_raw(Box::new(weak_box))) };
            let erased: ErasedWeakMapBoxPointer = ptr;

            gc.weak_maps.push(erased);

            weak_map
        })
    }

    fn manage_state(gc: &mut BoaGc) {
        if gc.runtime.collecting || GC_DROPPING.with(Cell::get) {
            return;
        }

        let exceeded_threshold = gc.runtime.bytes_allocated > gc.config.threshold;
        let zeal_triggered = match gc.config.zeal {
            GcZeal::Off | GcZeal::Safepoint => false,
            GcZeal::Alloc => true,
            GcZeal::FullEvery(every) => {
                if every == 0 {
                    false
                } else {
                    gc.runtime.alloc_count = gc.runtime.alloc_count.saturating_add(1);
                    if gc.runtime.alloc_count >= every {
                        gc.runtime.alloc_count = 0;
                        true
                    } else {
                        false
                    }
                }
            }
        };

        if !exceeded_threshold && !zeal_triggered {
            return;
        }

        Collector::collect(gc);

        if exceeded_threshold {
            let live = gc.runtime.bytes_allocated;
            let pct = gc.config.used_space_percentage.clamp(1, 99);
            // Grow threshold when live heap stays above the target live ratio; shrink gently
            // back down after a temporary spike drops below a quarter of the threshold.
            if live > gc.config.threshold / 100 * pct
                || (gc.config.threshold > DEFAULT_THRESHOLD && live < gc.config.threshold / 4)
            {
                gc.config.threshold = (live.saturating_mul(100) / pct).max(DEFAULT_THRESHOLD);
            }
        }
    }
}

struct Unreachables {
    strong: Vec<GcErasedPointer>,
    weak: Vec<NonNull<dyn ErasedEphemeronBox>>,
}

/// This collector currently functions in four main phases
///
/// Mark -> Finalize -> Mark -> Sweep
///
/// 1. Mark nodes as reachable.
/// 2. Finalize the unreachable nodes.
/// 3. Mark again because `Finalize::finalize` can potentially resurrect dead nodes.
/// 4. Sweep and drop all dead nodes.
///
/// A better approach in a more concurrent structure may be to reorder.
///
/// Mark -> Sweep -> Finalize
struct Collector;

/// Resets [`GcRuntimeData::collecting`] on scope exit, even when unwinding.
struct CollectingGuard<'a>(&'a mut BoaGc);

impl Drop for CollectingGuard<'_> {
    fn drop(&mut self) {
        self.0.runtime.collecting = false;
    }
}

impl Collector {
    /// Run a collection on the full heap.
    fn collect(gc: &mut BoaGc) {
        if gc.runtime.collecting {
            return;
        }
        gc.runtime.collecting = true;
        let guard = CollectingGuard(gc);
        let gc = &mut *guard.0;

        gc.runtime.collections += 1;
        // Before anything is freed: whoever keeps addresses of allocations, checked against
        // this count, sees them as possibly stale from here on.
        COLLECTIONS.with(|count| count.set(count.get() + 1));
        // What the last collection left unfreed goes first: the heap walked below is only the
        // nodes still in it.
        // SAFETY: `unfreed` only holds nodes a collection found unreachable and finalized.
        unsafe { Self::free_unfreed(gc, usize::MAX) };

        Self::trace_non_roots(gc);

        let mut tracer = Tracer::new();

        let unreachables = Self::mark_heap(&mut tracer, &gc.strongs, &gc.weaks, &gc.weak_maps);

        assert!(tracer.is_empty(), "The queue should be empty");

        // Only finalize if there are any unreachable nodes.
        if !unreachables.strong.is_empty() || !unreachables.weak.is_empty() {
            // Finalize all the unreachable nodes.
            // SAFETY: All passed pointers are valid, since we won't deallocate until `Self::sweep`.
            unsafe { Self::finalize(&unreachables) };

            // A finalizer can resurrect a node only by keeping a new reference to it, which makes
            // it a root; marking again from the roots is for that, and is skipped when no dead
            // node became one. Marked nodes are not traced again, so a second marking with no new
            // root marks nothing and only walks the heap. With ephemerons among the dead, whose
            // finalizers are harder to see through, it always runs.
            let resurrected = !unreachables.weak.is_empty()
                || unreachables.strong.iter().any(|node| {
                    // SAFETY: nothing has been freed yet.
                    unsafe { node.as_ref() }.is_rooted()
                });
            if resurrected {
                // Reuse the tracer's already allocated capacity.
                let _final_unreachables =
                    Self::mark_heap(&mut tracer, &gc.strongs, &gc.weaks, &gc.weak_maps);
            }
        }

        // SAFETY: The head of our linked list is always valid per the invariants of our GC.
        unsafe {
            Self::sweep(
                &mut gc.strongs,
                &mut gc.weaks,
                &mut gc.unfreed,
                &mut gc.runtime.bytes_allocated,
            );
        }

        // Weak maps have to be cleared after the sweep, since the process dereferences GcBoxes.
        gc.weak_maps.retain(|w| {
            // SAFETY: The caller must ensure the validity of every node of `heap_start`.
            let node_ref = unsafe { w.as_ref() };

            if node_ref.is_live() {
                node_ref.clear_dead_entries();

                true
            } else {
                // SAFETY:
                // The `Allocator` must always ensure its start node is a valid, non-null pointer that
                // was allocated by `Box::from_raw(Box::new(..))`.
                let _unmarked_node = unsafe { Box::from_raw(w.as_ptr()) };

                false
            }
        });

        shrink_if_sparse(&mut gc.strongs);
        shrink_if_sparse(&mut gc.weaks);
        shrink_if_sparse(&mut gc.weak_maps);
    }

    fn trace_non_roots(gc: &BoaGc) {
        // Count all the handles located in GC heap.
        // Then, we can find whether there is a reference from other places, and they are the roots.
        for node in &gc.strongs {
            // SAFETY: node must be valid as this phase cannot drop any node.
            let trace_non_roots_fn = unsafe { node.as_ref() }.trace_non_roots_fn();

            // SAFETY: The function pointer is appropriate for this node type because we extract it from it's VTable.
            unsafe {
                trace_non_roots_fn(*node);
            }
        }

        for eph in &gc.weaks {
            // SAFETY: node must be valid as this phase cannot drop any node.
            let eph_ref = unsafe { eph.as_ref() };
            eph_ref.trace_non_roots();
        }
    }

    /// Walk the heap and mark any nodes deemed reachable
    fn mark_heap(
        tracer: &mut Tracer,
        strongs: &[GcErasedPointer],
        weaks: &[EphemeronPointer],
        weak_maps: &[ErasedWeakMapBoxPointer],
    ) -> Unreachables {
        // Walk the list, tracing and marking the nodes
        let mut strong_dead = Vec::new();
        let mut pending_ephemerons = Vec::new();

        // === Preliminary mark phase ===
        //
        // 0. Get the naive list of possibly dead nodes.
        for node in strongs {
            // SAFETY: node must be valid as this phase cannot drop any node.
            let node_ref = unsafe { node.as_ref() };
            if node_ref.is_rooted() {
                // SAFETY: all nodes must be valid as this phase cannot drop any node.
                unsafe {
                    tracer.enqueue(*node);
                    tracer.trace_until_empty();
                }
            } else if !node_ref.is_marked() {
                strong_dead.push(*node);
            }
        }

        // 0.1. Early return if there are no ephemerons in the GC
        if weaks.is_empty() {
            strong_dead.retain_mut(|node| {
                // SAFETY: node must be valid as this phase cannot drop any node.
                unsafe { !node.as_ref().is_marked() }
            });
            return Unreachables {
                strong: strong_dead,
                weak: Vec::new(),
            };
        }

        // === Weak mark phase ===
        //
        //
        // 1. Get the naive list of ephemerons that are supposedly dead or their key is dead and
        // trace all the ephemerons that have roots and their keys are live. Also remove from
        // this list the ephemerons that are marked but their value is dead.
        for eph in weaks {
            // SAFETY: node must be valid as this phase cannot drop any node.
            let eph_ref = unsafe { eph.as_ref() };
            let header = eph_ref.header();
            if header.is_rooted() {
                header.mark();
            }
            // SAFETY: the garbage collector ensures `eph_ref` always points to valid data.
            if unsafe { !eph_ref.trace(tracer) } {
                pending_ephemerons.push(*eph);
            }

            // SAFETY: all nodes must be valid as this phase cannot drop any node.
            unsafe {
                tracer.trace_until_empty();
            }
        }

        // 2. Trace all the weak pointers in the live weak maps to make sure they do not get swept.
        for w in weak_maps {
            // SAFETY: node must be valid as this phase cannot drop any node.
            let node_ref = unsafe { w.as_ref() };

            // SAFETY: The garbage collector ensures that all nodes are valid.
            unsafe { node_ref.trace(tracer) };

            // SAFETY: all nodes must be valid as this phase cannot drop any node.
            unsafe {
                tracer.trace_until_empty();
            }
        }

        // 3. Iterate through all pending ephemerons, removing the ones which have been successfully
        // traced. If there are no changes in the pending ephemerons list, it means that there are no
        // more reachable ephemerons from the remaining ephemeron values.
        let mut previous_len = pending_ephemerons.len();
        loop {
            pending_ephemerons.retain_mut(|eph| {
                // SAFETY: node must be valid as this phase cannot drop any node.
                let eph_ref = unsafe { eph.as_ref() };
                // SAFETY: the garbage collector ensures `eph_ref` always points to valid data.
                let is_key_marked = unsafe { !eph_ref.trace(tracer) };

                // SAFETY: all nodes must be valid as this phase cannot drop any node.
                unsafe {
                    tracer.trace_until_empty();
                }

                is_key_marked
            });

            if previous_len == pending_ephemerons.len() {
                break;
            }

            previous_len = pending_ephemerons.len();
        }

        // 4. The remaining list should contain the ephemerons that are either unreachable or its key
        // is dead. Cleanup the strong pointers since this procedure could have marked some more strong
        // pointers.
        strong_dead.retain_mut(|node| {
            // SAFETY: node must be valid as this phase cannot drop any node.
            unsafe { !node.as_ref().is_marked() }
        });

        Unreachables {
            strong: strong_dead,
            weak: pending_ephemerons,
        }
    }

    /// # Safety
    ///
    /// Passing a `strong` or a `weak` vec with invalid pointers will result in Undefined Behaviour.
    unsafe fn finalize(unreachables: &Unreachables) {
        for &node in &unreachables.strong {
            // SAFETY: The caller must ensure all pointers inside `unreachables.strong` are valid.
            let node_ref = unsafe { node.as_ref() };
            let run_finalizer_fn = node_ref.run_finalizer_fn();

            // SAFETY: The function pointer is appropriate for this node type because we extract it from it's VTable.
            unsafe {
                run_finalizer_fn(node);
            }
        }
        for &node in &unreachables.weak {
            // SAFETY: The caller must ensure all pointers inside `unreachables.weak` are valid.
            let node = unsafe { node.as_ref() };
            node.finalize_and_clear();
        }
    }

    /// # Safety
    ///
    /// - Providing an invalid pointer in the `heap_start` or in any of the headers of each
    ///   node will result in Undefined Behaviour.
    /// - Providing a list of pointers that weren't allocated by `Box::into_raw(Box::new(..))`
    ///   will result in Undefined Behaviour.
    unsafe fn sweep(
        strong: &mut Vec<GcErasedPointer>,
        weak: &mut Vec<EphemeronPointer>,
        unfreed: &mut Vec<GcErasedPointer>,
        total_allocated: &mut usize,
    ) {
        let _guard = DropGuard::new();

        strong.retain(|node| {
            // SAFETY: The caller must ensure the validity of every node of `heap_start`.
            let node_ref = unsafe { node.as_ref() };
            if node_ref.is_marked() {
                node_ref.header.unmark();
                node_ref.reset_non_root_count();

                true
            } else {
                // Out of the heap now, freed later; see `BoaGc::unfreed`.
                *total_allocated -= node_ref.size();
                unfreed.push(*node);

                false
            }
        });

        weak.retain(|eph| {
            // SAFETY: The caller must ensure the validity of every node of `heap_start`.
            let eph_ref = unsafe { eph.as_ref() };
            let header = eph_ref.header();
            if header.is_marked() {
                header.unmark();
                header.reset_non_root_count();

                true
            } else {
                // SAFETY: The algorithm ensures only unmarked/unreachable pointers are dropped.
                // The caller must ensure all pointers were allocated by `Box::into_raw(Box::new(..))`.
                let unmarked_eph = unsafe { Box::from_raw(eph.as_ptr()) };
                let unallocated_bytes = size_of_val(&*unmarked_eph);
                *total_allocated -= unallocated_bytes;

                false
            }
        });
    }

    /// Frees up to `count` of the nodes collections left unfreed.
    ///
    /// # Safety
    ///
    /// Every node in `gc.unfreed` must have been found unreachable and finalized by a
    /// collection, and not freed since.
    unsafe fn free_unfreed(gc: &mut BoaGc, count: usize) {
        if gc.unfreed.is_empty() {
            return;
        }
        let _guard = DropGuard::new();
        let keep = gc.unfreed.len().saturating_sub(count);
        for node in gc.unfreed.drain(keep..) {
            // SAFETY: The function pointer is appropriate for this node type because we extract
            // it from its VTable; the node is unreachable, finalized and not yet freed.
            unsafe {
                let drop_fn = node.as_ref().drop_fn();
                drop_fn(node);
            }
        }
        if gc.unfreed.is_empty() {
            gc.unfreed = Vec::new();
        }
    }

    // Clean up the heap when BoaGc is dropped
    fn dump(gc: &mut BoaGc) {
        // SAFETY: `unfreed` only holds nodes a collection found unreachable and finalized.
        unsafe { Self::free_unfreed(gc, usize::MAX) };
        // Weak maps have to be dropped first, since the process dereferences GcBoxes.
        // This can be done without initializing a dropguard since no GcBox's are being dropped.
        for node in mem::take(&mut gc.weak_maps) {
            // SAFETY:
            // The `Allocator` must always ensure its start node is a valid, non-null pointer that
            // was allocated by `Box::from_raw(Box::new(..))`.
            let _unmarked_node = unsafe { Box::from_raw(node.as_ptr()) };
        }

        // Not initializing a dropguard since this should only be invoked when BOA_GC is being dropped.
        let _guard = DropGuard::new();

        for node in mem::take(&mut gc.strongs) {
            // SAFETY:
            // The `Allocator` must always ensure its start node is a valid, non-null pointer that
            // was allocated by `Box::from_raw(Box::new(..))`.
            let drop_fn = unsafe { node.as_ref() }.drop_fn();

            // SAFETY: The function pointer is appropriate for this node type because we extract it from it's VTable.
            unsafe {
                drop_fn(node);
            }
        }

        for node in mem::take(&mut gc.weaks) {
            // SAFETY:
            // The `Allocator` must always ensure its start node is a valid, non-null pointer that
            // was allocated by `Box::from_raw(Box::new(..))`.
            let _unmarked_node = unsafe { Box::from_raw(node.as_ptr()) };
        }
    }
}

/// Shrinks a GC tracking vector only when its spare capacity far exceeds its live length,
/// avoiding shrink-to-fit thrashing on the very next allocation after collection.
fn shrink_if_sparse<T>(vec: &mut Vec<T>) {
    if vec.capacity() > vec.len().saturating_mul(4) && vec.capacity() > 4096 {
        vec.shrink_to(vec.len().saturating_mul(2).max(256));
    }
}

/// What this thread's collector holds, for a host that reports its memory.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct GcStats {
    /// The bytes of the nodes allocated and not yet freed (a dead node a collection has not freed
    /// yet counts).
    pub bytes_allocated: usize,
    /// The bytes allocated at which the next collection runs.
    pub threshold: usize,
    /// The collections this thread has run.
    pub collections: usize,
    /// The nodes of strong references the collector tracks.
    pub nodes: usize,
    /// The nodes a collection found dead and has not freed yet.
    pub unfreed: usize,
}

/// What this thread's collector holds. Changes nothing.
#[must_use]
pub fn stats() -> GcStats {
    BOA_GC.with(|current| {
        let gc = current.borrow();
        GcStats {
            bytes_allocated: gc.runtime.bytes_allocated,
            threshold: gc.config.threshold,
            collections: gc.runtime.collections,
            nodes: gc.strongs.len(),
            unfreed: gc.unfreed.len(),
        }
    })
}

/// Returns the garbage collector zeal mode for this thread.
#[must_use]
pub fn zeal() -> GcZeal {
    BOA_GC.with(|current| current.borrow().config.zeal)
}

/// Sets the garbage collector zeal mode for this thread and resets its allocation counter.
pub fn set_zeal(zeal: GcZeal) {
    BOA_GC.with(|current| {
        let mut gc = current.borrow_mut();
        gc.config.zeal = zeal;
        gc.runtime.alloc_count = 0;
    });
}

/// Forcefully runs a garbage collection of all inaccessible nodes.
pub fn force_collect() {
    BOA_GC.with(|current| {
        let mut gc = current.borrow_mut();

        if gc.runtime.bytes_allocated > 0 {
            Collector::collect(&mut gc);
        }
        // Forced: what it found dead is freed now, too.
        // SAFETY: `unfreed` only holds nodes a collection found unreachable and finalized.
        unsafe { Collector::free_unfreed(&mut gc, usize::MAX) };
    });
}

#[cfg(test)]
mod test;

/// Returns `true` is any weak maps are currently allocated.
#[cfg(test)]
#[must_use]
pub fn has_weak_maps() -> bool {
    BOA_GC.with(|current| {
        let gc = current.borrow();

        !gc.weak_maps.is_empty()
    })
}

#[cfg(test)]
mod zeal_tests {
    use super::{Allocator, BOA_GC, Collector, Gc, GcZeal, set_zeal, stats, zeal};

    #[test]
    fn parse_valid_zeal_modes() {
        assert_eq!(GcZeal::parse("off"), Some(GcZeal::Off));
        assert_eq!(GcZeal::parse(" OFF "), Some(GcZeal::Off));
        assert_eq!(GcZeal::parse("alloc"), Some(GcZeal::Alloc));
        assert_eq!(GcZeal::parse("Alloc"), Some(GcZeal::Alloc));
        assert_eq!(GcZeal::parse("safepoint"), Some(GcZeal::Safepoint));
        assert_eq!(GcZeal::parse("SAFEPOINT"), Some(GcZeal::Safepoint));
        assert_eq!(GcZeal::parse("full:1"), Some(GcZeal::FullEvery(1)));
        assert_eq!(GcZeal::parse(" FULL:12 "), Some(GcZeal::FullEvery(12)));
    }

    #[test]
    fn parse_invalid_zeal_modes() {
        for invalid in [
            "",
            "   ",
            "0",
            "1",
            "bogus",
            "full",
            "full:",
            "full:0",
            "full:-3",
            "full:abc",
            "full:1:2",
            "full: 4",
            "full:99999999999999999999",
        ] {
            assert_eq!(
                GcZeal::parse(invalid),
                None,
                "expected `{invalid}` to be rejected"
            );
        }
    }

    #[test]
    fn from_lookup_handles_missing_valid_and_invalid() {
        assert_eq!(GcZeal::from_lookup(|_| None), GcZeal::Off);
        assert_eq!(
            GcZeal::from_lookup(|k| (k == "BOA_GC_ZEAL").then(|| "alloc".to_string())),
            GcZeal::Alloc
        );
        assert_eq!(
            GcZeal::from_lookup(|k| (k == "BOA_GC_ZEAL").then(|| "full:5".to_string())),
            GcZeal::FullEvery(5)
        );
        assert_eq!(
            GcZeal::from_lookup(|k| (k == "BOA_GC_ZEAL").then(|| "full:0".to_string())),
            GcZeal::Off
        );
    }

    #[test]
    fn zeal_alloc_collects_on_every_allocation() {
        let handle = std::thread::spawn(|| {
            set_zeal(GcZeal::Off);
            assert_eq!(zeal(), GcZeal::Off);
            let before_off = stats().collections;
            let _keep: Vec<_> = (0_u32..4).map(Gc::new).collect();
            assert_eq!(stats().collections, before_off);

            set_zeal(GcZeal::Alloc);
            assert_eq!(zeal(), GcZeal::Alloc);
            let before = stats().collections;
            let a = Gc::new(1_u32);
            assert_eq!(stats().collections, before + 1);
            let b = Gc::new(2_u32);
            assert_eq!(stats().collections, before + 2);
            let c = Gc::new(3_u32);
            assert_eq!(stats().collections, before + 3);
            assert_eq!((*a, *b, *c), (1, 2, 3));

            set_zeal(GcZeal::Off);
            let after_off = stats().collections;
            let _d = Gc::new(4_u32);
            assert_eq!(stats().collections, after_off);
        });
        handle.join().unwrap();
    }

    #[test]
    fn zeal_full_every_collects_on_nth_allocation() {
        let handle = std::thread::spawn(|| {
            set_zeal(GcZeal::FullEvery(3));
            assert_eq!(zeal(), GcZeal::FullEvery(3));
            let base = stats().collections;
            let mut roots = Vec::new();
            for expected_delta in [0, 0, 1, 1, 1, 2, 2] {
                roots.push(Gc::new(expected_delta));
                assert_eq!(stats().collections, base + expected_delta);
            }

            // Changing zeal resets the allocation counter.
            set_zeal(GcZeal::FullEvery(2));
            let reset_base = stats().collections;
            roots.push(Gc::new(10_usize));
            assert_eq!(stats().collections, reset_base);
            roots.push(Gc::new(11_usize));
            assert_eq!(stats().collections, reset_base + 1);
            assert_eq!(roots.len(), 9);
        });
        handle.join().unwrap();
    }

    #[test]
    fn zeal_safepoint_and_zero_interval_do_not_collect_early() {
        let handle = std::thread::spawn(|| {
            set_zeal(GcZeal::Safepoint);
            let base = stats().collections;
            let _a: Vec<_> = (0_u32..5).map(Gc::new).collect();
            assert_eq!(stats().collections, base);

            set_zeal(GcZeal::FullEvery(0));
            let _b: Vec<_> = (0_u32..5).map(Gc::new).collect();
            assert_eq!(stats().collections, base);
        });
        handle.join().unwrap();
    }

    #[test]
    fn collecting_flag_prevents_reentrant_collection() {
        let handle = std::thread::spawn(|| {
            set_zeal(GcZeal::Alloc);
            let _root = Gc::new(42_u32);
            BOA_GC.with(|cell| {
                let mut gc = cell.borrow_mut();
                let before = gc.runtime.collections;
                gc.runtime.collecting = true;
                Allocator::manage_state(&mut gc);
                Collector::collect(&mut gc);
                assert_eq!(gc.runtime.collections, before);
                gc.runtime.collecting = false;
                Collector::collect(&mut gc);
                assert_eq!(gc.runtime.collections, before + 1);
                assert!(!gc.runtime.collecting);
            });
        });
        handle.join().unwrap();
    }
}
