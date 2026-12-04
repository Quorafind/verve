//! Chunked immobile slot storage backing `Scope` and `Local` handles.

use core::cell::{Cell, RefCell};
use core::fmt;
use core::ptr::NonNull;
use std::rc::Rc;

use boa_jit_abi::RawValue;

const SCOPE_CHUNK_LEN: usize = 256;

/// Stable pointer to an active `Cell<RawValue>` slot inside [`ScopeArena`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RawScopeSlot(NonNull<Cell<RawValue>>);

impl RawScopeSlot {
    pub(crate) fn get(self) -> RawValue {
        // SAFETY: `Local<'s, T>` / `LocalValue<'s>` bind `self` to an active `Scope<'s>`, so
        // the owning `ScopeArenaInner` and its immobile chunk stay live and shared via `Cell`.
        unsafe { self.0.as_ref().get() }
    }
}

#[derive(Default)]
struct ArenaState {
    chunks: Vec<NonNull<[Cell<RawValue>; SCOPE_CHUNK_LEN]>>,
    next_slot: usize,
    free_slots: Vec<usize>,
    frames: Vec<Vec<usize>>,
    active_slots: usize,
}

impl ArenaState {
    fn slot_ptr(&self, idx: usize) -> NonNull<Cell<RawValue>> {
        let base = self.chunks[idx / SCOPE_CHUNK_LEN]
            .as_ptr()
            .cast::<Cell<RawValue>>();
        // SAFETY: `idx % SCOPE_CHUNK_LEN < SCOPE_CHUNK_LEN` inside an immobile owned chunk.
        NonNull::new(unsafe { base.add(idx % SCOPE_CHUNK_LEN) }).expect("non-null slot")
    }

    fn ensure_slot(&mut self) -> usize {
        if let Some(idx) = self.free_slots.pop() {
            return idx;
        }
        let idx = self.next_slot;
        self.next_slot = idx.checked_add(1).expect("ScopeArena slot count overflow");
        if idx / SCOPE_CHUNK_LEN >= self.chunks.len() {
            let boxed = Box::new([const { Cell::new(RawValue::HOLE) }; SCOPE_CHUNK_LEN]);
            self.chunks
                .push(NonNull::new(Box::into_raw(boxed)).expect("non-null chunk"));
        }
        idx
    }
}

impl Drop for ArenaState {
    fn drop(&mut self) {
        for chunk in self.chunks.drain(..) {
            // SAFETY: Each chunk came from `Box::into_raw` in `ensure_slot`, and `ArenaState`
            // drops only after `Rc<ScopeArenaInner>` hits zero so no `Scope`/`Local` exists.
            drop(unsafe { Box::from_raw(chunk.as_ptr()) });
        }
    }
}

/// Shared interior-mutable storage for all active `Scope` frames belonging to one [`crate::Heap`].
pub(crate) struct ScopeArenaInner {
    pub(crate) heap_id: u64,
    state: RefCell<ArenaState>,
}

impl fmt::Debug for ScopeArenaInner {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let s = self.state.borrow();
        write!(
            f,
            "ScopeArena(frames={}, live={})",
            s.frames.len(),
            s.active_slots
        )
    }
}

impl ScopeArenaInner {
    pub(crate) fn push_frame(&self) -> usize {
        let mut s = self.state.borrow_mut();
        s.frames.push(Vec::new());
        s.frames.len() - 1
    }

    pub(crate) fn pop_frame(&self, frame_id: usize) {
        let mut s = self.state.borrow_mut();
        assert_eq!(s.frames.len().saturating_sub(1), frame_id, "Scope LIFO");
        if let Some(frame) = s.frames.pop() {
            s.active_slots = s.active_slots.saturating_sub(frame.len());
            for idx in frame {
                let slot = s.slot_ptr(idx);
                // SAFETY: `slot` lies in an active immobile chunk, mutated only via `Cell`.
                unsafe { slot.as_ref().set(RawValue::HOLE) };
                s.free_slots.push(idx);
            }
            if s.frames.is_empty() {
                s.free_slots.clear();
                s.next_slot = 0;
            }
        }
    }

    pub(crate) fn alloc_slot(&self, frame_id: usize, value: RawValue) -> RawScopeSlot {
        let mut s = self.state.borrow_mut();
        assert!(frame_id < s.frames.len(), "Scope frame is no longer active");
        let idx = s.ensure_slot();
        let slot = s.slot_ptr(idx);
        // SAFETY: `slot` lies in an immobile chunk owned by `s.chunks`.
        unsafe { slot.as_ref().set(value) };
        s.frames[frame_id].push(idx);
        s.active_slots += 1;
        RawScopeSlot(slot)
    }

    pub(crate) fn live_count(&self) -> usize {
        self.state.borrow().active_slots
    }

    pub(crate) fn visit_active_slots(&self, mut f: impl FnMut(&Cell<RawValue>)) {
        let s = self.state.borrow();
        for frame in &s.frames {
            for &idx in frame {
                let slot = s.slot_ptr(idx);
                // SAFETY: `slot` lies in an active immobile chunk while `s` remains borrowed.
                f(unsafe { slot.as_ref() });
            }
        }
    }
}

/// Owned handle to a heap's chunked scope root arena.
#[derive(Debug)]
pub(crate) struct ScopeArena(pub(crate) Rc<ScopeArenaInner>);

impl ScopeArena {
    pub(crate) fn new(heap_id: u64) -> Self {
        Self(Rc::new(ScopeArenaInner {
            heap_id,
            state: RefCell::new(ArenaState::default()),
        }))
    }
}
