//! Fixed-size 48-byte in-heap [`SharedFunctionInfo`] cell shared by all closures created from
//! the same function literal or `CodeBlock`.

#![cfg_attr(not(test), forbid(clippy::unwrap_used))]

use core::any::TypeId;
use core::cell::Cell;
use core::mem::{align_of, offset_of, size_of};

use boa_heap::{
    CELL_ALIGN, CellHeader, CellKind, CellPtr, CellRef, CellShape, Heap, RawValue, SizeRule,
    Visitor, cell_prefix_ref, cell_ptr_from_raw_value, mark_dirty_cell, raw_value_slot_ref,
};
use boa_jit_abi::{
    FunctionKind, SFI_BASELINE_CODE_OFFSET, SFI_BYTECODE_OFFSET, SFI_DEOPT_COUNT_OFFSET,
    SFI_EXPECTED_PROPERTIES_OFFSET, SFI_FEEDBACK_METADATA_OFFSET, SFI_FLAGS_OFFSET,
    SFI_FORMAL_COUNT_OFFSET, SFI_KIND_OFFSET, SFI_LENGTH_OFFSET, SFI_OPT_ATTEMPTS_OFFSET, SFI_SIZE,
    SFI_TIER_OFFSET, SfiFlags, TierState,
};

use crate::heap::HeapBox;
use crate::object::shape::v2::TempRoot;

use super::CodeBlock;

/// 48-byte finalizer-free in-heap metadata cell shared across closures of one JS function.
#[repr(C)]
pub struct SharedFunctionInfo {
    pub header: CellHeader,
    pub bytecode: Cell<RawValue>,
    pub feedback_metadata: Cell<RawValue>,
    pub baseline_code: Cell<RawValue>,
    pub length: u16,
    pub formal_count: u16,
    pub expected_properties: Cell<u16>,
    pub kind: FunctionKind,
    pub tier: Cell<TierState>,
    pub flags: Cell<SfiFlags>,
    pub deopt_count: Cell<u16>,
    pub opt_attempts: Cell<u16>,
}

const _: () = {
    type Sfi = SharedFunctionInfo;
    assert!(size_of::<Sfi>() == SFI_SIZE && SFI_SIZE == 48 && align_of::<Sfi>() == CELL_ALIGN);
    assert!(offset_of!(Sfi, header) == 0 && offset_of!(Sfi, bytecode) == SFI_BYTECODE_OFFSET);
    assert!(offset_of!(Sfi, feedback_metadata) == SFI_FEEDBACK_METADATA_OFFSET);
    assert!(offset_of!(Sfi, baseline_code) == SFI_BASELINE_CODE_OFFSET);
    assert!(
        offset_of!(Sfi, length) == SFI_LENGTH_OFFSET
            && offset_of!(Sfi, formal_count) == SFI_FORMAL_COUNT_OFFSET
            && offset_of!(Sfi, expected_properties) == SFI_EXPECTED_PROPERTIES_OFFSET
            && offset_of!(Sfi, kind) == SFI_KIND_OFFSET
            && offset_of!(Sfi, tier) == SFI_TIER_OFFSET
            && offset_of!(Sfi, flags) == SFI_FLAGS_OFFSET
            && offset_of!(Sfi, deopt_count) == SFI_DEOPT_COUNT_OFFSET
            && offset_of!(Sfi, opt_attempts) == SFI_OPT_ATTEMPTS_OFFSET
    );
};

fn trace_sfi_cell(cell: CellRef<'_>, visitor: &mut Visitor) {
    #[cfg(feature = "jit")]
    if visitor.releasing_idle_caches() {
        // 在记录出边前断开机器码。本轮仍正常标记函数的字节码及反馈元数据。
        SharedFunctionInfo::clear_baseline_code(cell.cell_ptr());
    }
    // SAFETY: Invoked by STW GC on a live, initialized `SharedFunctionInfo` cell.
    let sfi = unsafe { cell_prefix_ref::<SharedFunctionInfo>(cell.cell_ptr()) };
    visitor.visit_raw_value_slot(raw_value_slot_ref(&sfi.bytecode));
    visitor.visit_raw_value_slot(raw_value_slot_ref(&sfi.feedback_metadata));
    visitor.visit_raw_value_slot(raw_value_slot_ref(&sfi.baseline_code));
}

pub static SFI_CELL_KIND: CellKind = CellKind {
    name: "SharedFunctionInfo",
    size: SizeRule::Fixed(size_of::<SharedFunctionInfo>()),
    trace: trace_sfi_cell,
    finalize: None,
    type_id: TypeId::of::<SharedFunctionInfo>,
};

pub static SFI_CELL_SHAPE: CellShape = CellShape {
    kind: &SFI_CELL_KIND,
};

impl SharedFunctionInfo {
    /// Allocates a new 48-byte [`SharedFunctionInfo`] cell bound to `bytecode_cell`.
    #[must_use]
    pub fn alloc_in(
        bytecode_cell: CellPtr,
        length: u16,
        formal_count: u16,
        expected_properties: u16,
        kind: FunctionKind,
        flags: SfiFlags,
        heap: &mut Heap,
    ) -> CellPtr {
        let code_root = TempRoot::new(bytecode_cell);
        let sfi_cell = heap.alloc_fixed(
            &SFI_CELL_SHAPE,
            Self {
                header: CellHeader::new(&SFI_CELL_SHAPE),
                bytecode: Cell::new(RawValue::NULL),
                feedback_metadata: Cell::new(RawValue::NULL),
                baseline_code: Cell::new(RawValue::NULL),
                length,
                formal_count,
                expected_properties: Cell::new(expected_properties),
                kind,
                tier: Cell::new(TierState::Interpreted),
                flags: Cell::new(flags),
                deopt_count: Cell::new(0),
                opt_attempts: Cell::new(0),
            },
        );
        Self::set_bytecode(sfi_cell, code_root.cell_ptr());
        sfi_cell
    }

    #[inline]
    #[must_use]
    pub fn from_cell<'a>(cell: CellPtr) -> &'a Self {
        // SAFETY: Caller guarantees `cell` is a live, non-forwarded `SharedFunctionInfo`.
        unsafe { cell_prefix_ref::<Self>(cell) }
    }

    #[inline]
    #[must_use]
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn bytecode_cell(&self) -> Option<CellPtr> {
        cell_ptr_from_raw_value(self.bytecode.get())
    }

    #[inline]
    pub fn set_bytecode(sfi_cell: CellPtr, bytecode_cell: CellPtr) {
        let raw = bytecode_cell
            .to_raw_value()
            .expect("CodeBlock cell fits in RawValue");
        Self::from_cell(sfi_cell).bytecode.set(raw);
        mark_dirty_cell(sfi_cell);
    }

    #[inline]
    #[must_use]
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn feedback_metadata_cell(&self) -> Option<CellPtr> {
        cell_ptr_from_raw_value(self.feedback_metadata.get())
    }

    #[inline]
    pub fn set_feedback_metadata(sfi_cell: CellPtr, metadata_cell: CellPtr) {
        let raw = metadata_cell
            .to_raw_value()
            .expect("FeedbackMetadata cell fits in RawValue");
        Self::from_cell(sfi_cell).feedback_metadata.set(raw);
        mark_dirty_cell(sfi_cell);
    }

    #[cfg(feature = "jit")]
    #[inline]
    #[must_use]
    pub fn baseline_code_cell(&self) -> Option<CellPtr> {
        cell_ptr_from_raw_value(self.baseline_code.get())
    }

    #[cfg(feature = "jit")]
    #[inline]
    pub fn set_baseline_code(sfi_cell: CellPtr, code_cell: CellPtr) {
        let raw = code_cell.to_raw_value().expect("CodeCell fits in RawValue");
        let sfi = Self::from_cell(sfi_cell);
        sfi.baseline_code.set(raw);
        sfi.tier.set(TierState::Baseline);
        let flags = sfi
            .flags
            .get()
            .difference(SfiFlags::JIT_AGE_OLD | SfiFlags::JIT_BUDGET_DEFERRED)
            | SfiFlags::JIT_USED_RECENTLY;
        sfi.flags.set(flags);
        mark_dirty_cell(sfi_cell);
    }

    /// Marks `sfi_cell`'s compiled machine code as executed in the current GC epoch.
    #[cfg(feature = "jit")]
    #[inline]
    pub fn mark_jit_used(sfi_cell: CellPtr) {
        let sfi = Self::from_cell(sfi_cell);
        let flags = sfi.flags.get();
        if !flags.contains(SfiFlags::JIT_USED_RECENTLY) || flags.contains(SfiFlags::JIT_AGE_OLD) {
            sfi.flags.set(
                flags.difference(SfiFlags::JIT_AGE_OLD | SfiFlags::JIT_BUDGET_DEFERRED)
                    | SfiFlags::JIT_USED_RECENTLY,
            );
        }
    }

    /// Marks `sfi_cell` as temporarily rejected due to executable-code budget exhaustion so it can
    /// retry compilation once cold JIT code is flushed.
    #[cfg(feature = "jit")]
    #[inline]
    pub fn mark_jit_budget_deferred(sfi_cell: CellPtr) {
        let sfi = Self::from_cell(sfi_cell);
        sfi.flags
            .set(sfi.flags.get() | SfiFlags::JIT_BUDGET_DEFERRED);
    }

    /// Re-enables compilation on an SFI that was previously deferred solely by a full code budget.
    #[cfg(feature = "jit")]
    #[inline]
    pub fn retry_budget_deferred(sfi_cell: CellPtr) {
        let sfi = Self::from_cell(sfi_cell);
        let flags = sfi.flags.get();
        if flags.contains(SfiFlags::JIT_BUDGET_DEFERRED)
            && sfi.tier.get() == TierState::BaselineFailed
        {
            sfi.tier.set(TierState::Interpreted);
            sfi.flags
                .set(flags.difference(SfiFlags::JIT_BUDGET_DEFERRED));
        }
    }

    /// Advances the two-epoch code-aging state on `sfi_cell`, detaching its compiled T1/T2 code
    /// when it has gone unexecuted across two GC aging cycles (or one idle cycle under code-budget
    /// pressure). Returns `true` if compiled code was detached.
    #[cfg(feature = "jit")]
    #[inline]
    #[must_use]
    pub fn age_jit_code(sfi_cell: CellPtr, high_pressure: bool) -> bool {
        let sfi = Self::from_cell(sfi_cell);
        if sfi.baseline_code_cell().is_none() {
            return false;
        }
        let flags = sfi.flags.get();
        if flags.contains(SfiFlags::JIT_USED_RECENTLY) {
            sfi.flags
                .set(flags.difference(SfiFlags::JIT_USED_RECENTLY) | SfiFlags::JIT_AGE_OLD);
            return false;
        }
        if flags.contains(SfiFlags::JIT_AGE_OLD) || high_pressure {
            Self::clear_baseline_code(sfi_cell);
            return true;
        }
        sfi.flags.set(flags | SfiFlags::JIT_AGE_OLD);
        false
    }

    /// Detaches compiled baseline/optimized code from `sfi_cell` so idle executable pages can be
    /// reclaimed by GC and re-compiled on demand if the function runs again.
    #[cfg(feature = "jit")]
    #[inline]
    pub fn clear_baseline_code(sfi_cell: CellPtr) {
        let sfi = Self::from_cell(sfi_cell);
        sfi.baseline_code.set(RawValue::NULL);
        if matches!(sfi.tier.get(), TierState::Baseline | TierState::Optimized) {
            sfi.tier.set(TierState::Interpreted);
        }
        sfi.flags.set(
            sfi.flags
                .get()
                .difference(SfiFlags::JIT_USED_RECENTLY | SfiFlags::JIT_AGE_OLD),
        );
    }

    #[cfg(feature = "jit")]
    #[inline]
    #[must_use]
    pub fn tier(&self) -> TierState {
        self.tier.get()
    }

    #[cfg(feature = "jit")]
    #[inline]
    pub fn set_tier(sfi_cell: CellPtr, tier: TierState) {
        Self::from_cell(sfi_cell).tier.set(tier);
    }

    /// Returns the number of T2 deoptimizations recorded for this SFI.
    #[inline]
    #[must_use]
    #[allow(dead_code)]
    pub fn deopt_count(&self) -> u16 {
        self.deopt_count.get()
    }

    /// Increments and returns the saturating deoptimization count recorded for this SFI.
    #[inline]
    #[allow(dead_code)]
    pub fn increment_deopt_count(sfi_cell: CellPtr) -> u16 {
        let sfi = Self::from_cell(sfi_cell);
        let next = sfi.deopt_count.get().saturating_add(1);
        sfi.deopt_count.set(next);
        next
    }

    /// Increments and returns the saturating T2 optimization attempt count for this SFI.
    #[inline]
    #[allow(dead_code)]
    pub fn increment_opt_attempts(sfi_cell: CellPtr) -> u16 {
        let sfi = Self::from_cell(sfi_cell);
        let next = sfi.opt_attempts.get().saturating_add(1);
        sfi.opt_attempts.set(next);
        next
    }

    /// Updates `sfi_cell` in place after lazy compilation produces `compiled` and returns the
    /// possibly relocated `sfi_cell`.
    #[inline]
    #[must_use]
    pub fn update_compiled(
        sfi_cell: CellPtr,
        compiled: &HeapBox<CodeBlock>,
        heap: &mut Heap,
    ) -> CellPtr {
        let sfi_root = TempRoot::new(sfi_cell);
        let code_root = TempRoot::new(compiled.cell_ptr());
        let meta_cell = compiled.feedback_metadata.alloc_cell_in(heap);
        let live_sfi = sfi_root.cell_ptr();
        Self::set_bytecode(live_sfi, code_root.cell_ptr());
        Self::set_feedback_metadata(live_sfi, meta_cell);
        let sfi = Self::from_cell(live_sfi);
        sfi.flags.set(sfi_flags_from_code_block(compiled));
        sfi.expected_properties.set(compiled.expected_properties);
        live_sfi
    }

    /// Resets `sfi_cell` back to its lazy mmap code-cache stub when bytecode flushing evicts
    /// an idle compiled [`CodeBlock`], detaching feedback metadata and any compiled code.
    #[inline]
    pub fn reset_to_lazy_stub(sfi_cell: CellPtr, stub_cell: CellPtr) {
        Self::set_bytecode(sfi_cell, stub_cell);
        let sfi = Self::from_cell(sfi_cell);
        sfi.feedback_metadata.set(RawValue::NULL);
        sfi.baseline_code.set(RawValue::NULL);
        sfi.tier.set(TierState::Interpreted);
        sfi.flags.set(
            sfi.flags.get().difference(
                SfiFlags::JIT_USED_RECENTLY | SfiFlags::JIT_AGE_OLD | SfiFlags::JIT_BUDGET_DEFERRED,
            ) | SfiFlags::IS_LAZY,
        );
    }
}

/// Derives the [`FunctionKind`] classification for `code`.
#[must_use]
pub fn function_kind_from_code_block(code: &CodeBlock) -> FunctionKind {
    match (code.is_async(), code.is_generator()) {
        (true, true) => FunctionKind::AsyncGenerator,
        (true, false) => FunctionKind::Async,
        (false, true) => FunctionKind::Generator,
        (false, false) if code.is_derived_constructor() => FunctionKind::DerivedConstructor,
        (false, false) if code.is_class_constructor() => FunctionKind::BaseConstructor,
        (false, false) if code.this_mode.is_lexical() => FunctionKind::Arrow,
        (false, false) if !code.has_prototype_property() => FunctionKind::Method,
        (false, false) => FunctionKind::Normal,
    }
}

/// Derives the [`SfiFlags`] bitmask for `code`.
#[must_use]
pub fn sfi_flags_from_code_block(code: &CodeBlock) -> SfiFlags {
    let pairs = [
        (code.strict(), SfiFlags::STRICT),
        (
            code.has_binding_identifier(),
            SfiFlags::HAS_BINDING_IDENTIFIER,
        ),
        (code.is_class_constructor(), SfiFlags::IS_CLASS_CONSTRUCTOR),
        (
            code.in_class_field_initializer(),
            SfiFlags::IN_CLASS_FIELD_INITIALIZER,
        ),
        (
            code.is_derived_constructor(),
            SfiFlags::IS_DERIVED_CONSTRUCTOR,
        ),
        (code.is_async(), SfiFlags::IS_ASYNC),
        (code.is_generator(), SfiFlags::IS_GENERATOR),
        (
            code.has_prototype_property(),
            SfiFlags::HAS_PROTOTYPE_PROPERTY,
        ),
        (code.has_function_scope(), SfiFlags::HAS_FUNCTION_SCOPE),
        (code.is_lazy(), SfiFlags::IS_LAZY),
        (code.this_mode.is_lexical(), SfiFlags::LEXICAL_THIS),
    ];
    let mut flags = SfiFlags::EMPTY;
    for (set, bit) in pairs {
        if set {
            flags |= bit;
        }
    }
    flags
}
