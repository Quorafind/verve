//! GC-managed T2 optimizing JIT code cell ([`OptCode`]) and deoptimization metadata (JIT v2 J7-1).

#![cfg_attr(not(test), forbid(clippy::unwrap_used))]

use core::cell::Cell;
use core::mem::{offset_of, size_of};

use boa_heap::{
    CellHeader, CellPtr, RawValue, Trace, Visitor, managed_payload_ref, raw_value_slot_ref,
};
use boa_masm::exec::ExecRegion;
use boa_mir::lower::{DeoptLayout, FastRegExtra};
use boa_mir::{Dependency, FrameState, VirtualObject};
use boa_string::JsString;

use boa_core::heap::HeapOptCell;
use boa_core::vm::source_info::SourceInfo;

/// `OptFastHeader::flags` bit 0: eligible for the native x86-64 T2-to-T2 trampoline fast path.
pub(crate) const OPT_FAST_OK: u32 = 1 << 0;
/// `OptFastHeader::flags` bit 1: callee requires a cached captured environment (`cached_env_fn/ctx`).
pub(crate) const OPT_FAST_NEEDS_ENV: u32 = 1 << 1;
/// `OptFastHeader::flags` bit 2: callee uses `this` in sloppy mode (requires `OBJECT_TAG` receiver).
pub(crate) const OPT_FAST_SLOPPY_THIS: u32 = 1 << 2;
/// `OptFastHeader::flags` bit 3: callee is pinned to a specific function identity (`cached_env_fn`).
pub(crate) const OPT_FAST_PIN_FN: u32 = 1 << 3;
/// `OptFastHeader::flags` bit 4: callee exposes a pure read-only register-passed `fast_reg_entry`
/// eligible for zero-`NativeT2Link` lightweight T2-to-T2 direct calls (O24).
pub(crate) const OPT_FAST_REG: u32 = 1 << 4;
/// `OptFastHeader::flags` bit 5: `fast_reg_entry`'s 4th register carries `env_bits` instead of `a2`.
pub(crate) const OPT_FAST_REG_ENV: u32 = 1 << 5;
/// `OptFastHeader::flags` bit 6: callee's captured `env_stack_idx` equals each closure's own
/// `FunctionObjectCell::context` (`FUNCTION_CONTEXT_OFFSET`), allowing multi-closure direct calls
/// without pinning to a single `cached_env_fn`.
pub(crate) const OPT_FAST_TOP_CTX: u32 = 1 << 6;
/// `OptFastHeader::flags` bit 7: `fast_reg_entry`'s 4th register carries `this` instead of `a2`.
pub(crate) const OPT_FAST_REG_THIS: u32 = 1 << 7;
/// `OptFastHeader::flags` bit 8: callee contains lowered `for-of` loops requiring
/// `ArrayIterator` protector close check on abnormal `Status::Exception` unwind.
pub(crate) const OPT_FAST_FOR_OF: u32 = 1 << 8;

/// Fixed 64-byte `#[repr(C)]` hot header placed at offset `0` of [`OptCode`] (cell offset `+8`
/// inside `ManagedCell<OptCode>`) so the native T2-to-T2 call trampoline reads every dispatch
/// field with fixed displacements and zero Rust/C ABI transitions.
#[repr(C)]
#[derive(Debug)]
pub(crate) struct OptFastHeader {
    pub(crate) entry_ptr: usize,
    pub(crate) const_pool_ptr: usize,
    pub(crate) inv_ptr: usize,
    /// Realm global object cell traced by moving GC for O(1) same-realm checks in direct T2 calls.
    pub(crate) realm_global: Cell<RawValue>,
    /// Monomorphic `(callee_fn, env_ctx)` cache for direct T2 calls to avoid `RefCell` borrows.
    pub(crate) cached_env_fn: Cell<RawValue>,
    pub(crate) cached_env_ctx: Cell<RawValue>,
    pub(crate) flags: u32,
    pub(crate) dep_protector_mask: u16,
    pub(crate) max_arg_count: u16,
    pub(crate) source_info_ptr: usize,
}

/// Compiled T2 SSA machine code cell managed by `boa_heap`.
///
/// Constant heap references (`Shape`, `Holder`, `ValidityCell`, `Function`) live in a heap-owned
/// `Box<[Cell<RawValue>]>` traced by moving GC so `JitContext::const_pool` stays at a fixed
/// address while every entry is updated in place on relocation.
#[repr(C)]
#[derive(Debug)]
#[allow(dead_code, clippy::struct_excessive_bools)]
pub(crate) struct OptCode {
    pub(crate) fast: OptFastHeader,
    pub(crate) region: ExecRegion,
    pub(crate) const_pool: Box<[Cell<RawValue>]>,
    /// Strong references keeping embedded `StoreLiteral` `JsString` raw pointers alive for the
    /// lifetime of this `OptCode`.
    pub(crate) string_consts: Box<[JsString]>,
    /// Optional function-object identity pinned by `GetFunctionObject` (`super.method()`), or `NULL`.
    pub(crate) expected_fn: Cell<RawValue>,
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
    /// Number of lowered `for-of`/`for-in` loops whose virtual slots follow `reg_count + 1`.
    pub(crate) iter_loop_count: u8,
    /// Bitmask of lowered iterator loops that are `for-in` (3 slots `[obj, keys, idx]`) vs `for-of` (2 slots).
    pub(crate) for_in_mask: u16,
    /// Top-level virtualized strict-mode `arguments` metadata: `(args_reg, create_end_pc)`.
    pub(crate) virtual_args: Option<(u16, u32)>,
    /// True when this OSR entry starts directly at an active `for-of` `IteratorNext` header
    /// reusing the caller VM frame's top `iterators` slot.
    pub(crate) osr_entry_for_of: bool,
    pub(crate) env_stack_idx: Option<u32>,
    pub(crate) global_env_len: Option<usize>,
    pub(crate) osr_pc: Option<u32>,
    /// Last `JumpLoop` back-edge PC belonging to this OSR loop (`0` for non-OSR code).
    pub(crate) osr_end_pc: u32,
    /// Immediate enclosing outer loop header PC when this OSR compiles a nested inner loop.
    pub(crate) osr_enclosing_pc: Option<u32>,
    /// Next OSR `OptCode` cell for another loop header PC in the same function (linked list).
    pub(crate) next_osr: HeapOptCell,
    pub(crate) invalidated: Box<Cell<u8>>,
    /// Heap-boxed source info at a stable address for zero-alloc `ShadowStack` entries in direct T2 calls.
    pub(crate) source_info: Box<SourceInfo>,
    pub(crate) stress_hits: Cell<u32>,
    /// Optional 16-byte-aligned register-passed lightweight leaf entry inside `region` (`0` = none).
    pub(crate) fast_reg_entry: usize,
    /// Meaning of `fast_reg_entry`'s 4th register (`a2`, `env_bits`, or `this_bits`).
    pub(crate) fast_reg_extra: FastRegExtra,
    pub(crate) dependencies: Box<[Dependency]>,
    /// Mapping `(fs_id_raw, outer_try_pc)` for deopt sites inside an enclosing `try` handler.
    pub(crate) try_exc_pcs: Box<[(u32, u32)]>,
    /// Mapping `(fs_id_raw, binding_indices)` for deopt sites with active `binding_stack` entries.
    pub(crate) binding_stacks: Box<[(u32, Box<[u32]>)]>,
}

/// Byte offset of `OptCode` payload inside `ManagedCell<OptCode>` (`#[repr(C)] { CellHeader, T }`).
pub(crate) const OPT_CELL_PAYLOAD_OFFSET: usize = size_of::<CellHeader>();

const _: () = {
    assert!(OPT_CELL_PAYLOAD_OFFSET == 8);
    assert!(offset_of!(OptCode, fast) == 0);
    assert!(size_of::<OptFastHeader>() == 64);
};

impl Trace for OptCode {
    fn trace(&self, visitor: &mut Visitor) {
        visitor.visit_raw_value_slot(raw_value_slot_ref(&self.fast.realm_global));
        visitor.visit_raw_value_slot(raw_value_slot_ref(&self.expected_fn));
        visitor.visit_raw_value_slot(raw_value_slot_ref(&self.fast.cached_env_fn));
        visitor.visit_raw_value_slot(raw_value_slot_ref(&self.fast.cached_env_ctx));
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

    /// Returns the enclosing outer-frame `try` bytecode PC for `deopt_id`, if any.
    #[inline]
    #[must_use]
    pub(crate) fn try_exc_pc_for_deopt(&self, deopt_id: u32) -> Option<u32> {
        if self.try_exc_pcs.is_empty() {
            return None;
        }
        let fs_raw = self.deopt_layouts.get(deopt_id as usize)?.fs.raw();
        self.try_exc_pcs
            .iter()
            .find_map(|&(id, pc)| (id == fs_raw).then_some(pc))
    }

    /// Returns the active `CallFrame::binding_stack` binding indices for `deopt_id`, if any.
    #[inline]
    #[must_use]
    pub(crate) fn binding_stack_for_deopt(&self, deopt_id: u32) -> Option<&[u32]> {
        if self.binding_stacks.is_empty() {
            return None;
        }
        let fs_raw = self.deopt_layouts.get(deopt_id as usize)?.fs.raw();
        self.binding_stacks
            .iter()
            .find_map(|(id, st)| (*id == fs_raw).then_some(st.as_ref()))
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
