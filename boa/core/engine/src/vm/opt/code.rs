//! GC-managed T2 optimizing JIT code cell ([`OptCode`]) and deoptimization metadata (JIT v2 J7-1).

#![cfg_attr(not(test), forbid(clippy::unwrap_used))]

use core::cell::Cell;

use boa_heap::{CellPtr, RawValue, Trace, Visitor, managed_payload_ref, raw_value_slot_ref};
use boa_masm::exec::ExecRegion;
use boa_mir::lower::DeoptLayout;
use boa_mir::{Dependency, FrameState, VirtualObject};
use boa_string::JsString;

use crate::heap::HeapOptCell;
use crate::vm::source_info::SourceInfo;

/// Compiled T2 SSA machine code cell managed by `boa_heap`.
///
/// Constant heap references (`Shape`, `Holder`, `ValidityCell`, `Function`) live in a heap-owned
/// `Box<[Cell<RawValue>]>` traced by moving GC so `JitContext::const_pool` stays at a fixed
/// address while every entry is updated in place on relocation.
#[derive(Debug)]
#[allow(dead_code, clippy::struct_excessive_bools)]
pub(crate) struct OptCode {
    pub(crate) region: ExecRegion,
    pub(crate) const_pool: Box<[Cell<RawValue>]>,
    /// Strong references keeping embedded `StoreLiteral` `JsString` raw pointers alive for the
    /// lifetime of this `OptCode`.
    pub(crate) string_consts: Box<[JsString]>,
    /// Realm global object cell traced by moving GC for O(1) same-realm checks in direct T2 calls.
    pub(crate) realm_global: Cell<RawValue>,
    /// Optional function-object identity pinned by `GetFunctionObject` (`super.method()`), or `NULL`.
    pub(crate) expected_fn: Cell<RawValue>,
    /// Monomorphic `(callee_fn, env_ctx)` cache for direct T2 calls to avoid `RefCell` borrows.
    pub(crate) cached_env_fn: Cell<RawValue>,
    pub(crate) cached_env_ctx: Cell<RawValue>,
    pub(crate) deopt_layouts: Box<[DeoptLayout]>,
    pub(crate) frame_states: Box<[FrameState]>,
    pub(crate) allocations: Box<[VirtualObject]>,
    /// Sorted `(return_code_offset, stack_slot_offsets_from_caller_sp)` Cranelift GC safepoints.
    pub(crate) safepoints: Box<[(u32, Box<[u32]>)]>,
    pub(crate) register_count: u32,
    pub(crate) max_arg_count: u32,
    pub(crate) uses_this: bool,
    pub(crate) uses_env_chain: bool,
    pub(crate) is_pure_read_only: bool,
    /// True when the function performs no heap writes/calls/side effects beyond pure nursery
    /// string concatenation (`AddGeneric`/`ConcatSlice`), eligible for TLAB-backed `DirectT2Batch`.
    pub(crate) is_pure_alloc_string: bool,
    pub(crate) is_strict: bool,
    pub(crate) direct_call_ok: bool,
    pub(crate) has_alloc: bool,
    /// True when the function contains any instruction that may allocate or trigger GC
    /// (`Op::Allocate`, `CallJs`, `CallNative`, or any GC-capable `CallRuntime`).
    pub(crate) may_gc: bool,
    /// True when the compiled function contains lowered synchronous array `for-of` handlers.
    pub(crate) has_for_of_handlers: bool,
    pub(crate) env_stack_idx: Option<u32>,
    pub(crate) global_env_len: Option<usize>,
    pub(crate) osr_pc: Option<u32>,
    /// Next OSR `OptCode` cell for another loop header PC in the same function (linked list).
    pub(crate) next_osr: HeapOptCell,
    pub(crate) invalidated: Box<Cell<u8>>,
    /// Heap-boxed source info at a stable address for zero-alloc `ShadowStack` entries in direct T2 calls.
    pub(crate) source_info: Box<SourceInfo>,
    pub(crate) stress_hits: Cell<u32>,
    pub(crate) dependencies: Box<[Dependency]>,
}

impl Trace for OptCode {
    fn trace(&self, visitor: &mut Visitor) {
        visitor.visit_raw_value_slot(raw_value_slot_ref(&self.realm_global));
        visitor.visit_raw_value_slot(raw_value_slot_ref(&self.expected_fn));
        visitor.visit_raw_value_slot(raw_value_slot_ref(&self.cached_env_fn));
        visitor.visit_raw_value_slot(raw_value_slot_ref(&self.cached_env_ctx));
        self.next_osr.trace(visitor);
        for slot in &self.const_pool {
            visitor.visit_raw_value_slot(raw_value_slot_ref(slot));
        }
    }
}

impl OptCode {
    /// Raw entry pointer to offset `0` of the compiled machine code.
    #[inline]
    #[must_use]
    pub(crate) fn entry_ptr(&self) -> *const u8 {
        self.region.as_ptr()
    }

    /// Stable pointer to `const_pool[0]` (or null when empty) for `JitContext::const_pool`.
    #[inline]
    #[must_use]
    pub(crate) fn const_pool_ptr(&self) -> usize {
        if self.const_pool.is_empty() {
            0
        } else {
            self.const_pool.as_ptr() as usize
        }
    }

    /// Stable pointer to the invalidation byte for `JitContext::code_invalidated`.
    #[inline]
    #[must_use]
    pub(crate) fn invalidated_ptr(&self) -> usize {
        core::ptr::from_ref(self.invalidated.as_ref()) as usize
    }

    /// Returns `true` if this T2 code cell has been invalidated.
    #[inline]
    #[must_use]
    pub(crate) fn is_invalidated(&self) -> bool {
        self.invalidated.get() != 0
    }

    /// Marks this T2 code cell as invalidated so future entries and lazy checks deoptimize.
    #[inline]
    pub(crate) fn invalidate(&self) {
        self.invalidated.set(1);
    }

    /// Returns the next OSR `OptCode` cell in this function's OSR chain, if any.
    #[inline]
    #[must_use]
    pub(crate) fn next_osr_cell(&self) -> Option<CellPtr> {
        self.next_osr.get()
    }

    /// Borrows a live `ManagedCell<OptCode>` payload reference.
    ///
    /// # Safety
    /// Caller guarantees `cell` is a live, non-forwarded `ManagedCell<OptCode>`.
    #[inline]
    #[must_use]
    pub(crate) unsafe fn from_cell<'a>(cell: CellPtr) -> &'a Self {
        // SAFETY: Caller upholds live `ManagedCell<OptCode>` invariant.
        unsafe { managed_payload_ref::<Self>(cell) }
    }
}
