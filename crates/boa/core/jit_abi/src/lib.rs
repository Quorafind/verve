//! Shared `#[repr(C)]` ABI definitions between `boa_heap`, `boa_masm`, `boa_mir`, and `boa_engine`.
//!
//! This crate has zero dependencies and holds only value encodings, layout offsets, status codes,
//! and runtime helper identifiers so compiler crates never touch the runtime or GC heap.

#![cfg_attr(not(test), forbid(clippy::unwrap_used))]

use core::mem::{offset_of, size_of};

/// Upper-16-bit tag for GC-managed compact in-heap `StringCell` pointers (positive signaling `NaN`
/// slot, never produced by `RawValue::from_f64` which canonicalizes all `NaN`s to `CANONICAL_NAN`).
pub const HEAP_STRING_TAG: u64 = 0x7FF7_0000_0000_0000;
/// Quiet canonical `NaN` bit pattern.
pub const CANONICAL_NAN: u64 = 0x7FF8_0000_0000_0000;
/// Upper-16-bit tag for 32-bit signed integers.
pub const INT32_TAG: u64 = 0x7FF9_0000_0000_0000;
/// Upper-16-bit tag for booleans (`0` = false, `1` = true).
pub const BOOLEAN_TAG: u64 = 0x7FFA_0000_0000_0000;
/// Encoded `false` value.
pub const FALSE_BITS: u64 = BOOLEAN_TAG;
/// Encoded `true` value.
pub const TRUE_BITS: u64 = BOOLEAN_TAG | 1;
/// Upper-16-bit tag for `null`, `undefined`, and the internal `HOLE` sentinel.
pub const OTHER_TAG: u64 = 0x7FFB_0000_0000_0000;
/// Encoded `null` value.
pub const NULL_BITS: u64 = OTHER_TAG;
/// Encoded `undefined` value.
pub const UNDEFINED_BITS: u64 = OTHER_TAG | 1;
/// Internal TDZ / sparse-element hole sentinel; must never escape to JavaScript.
pub const HOLE_BITS: u64 = OTHER_TAG | 2;
/// Upper-16-bit tag for GC object cell pointers.
pub const OBJECT_TAG: u64 = 0x7FFC_0000_0000_0000;
/// Upper-16-bit tag for string pointers.
pub const STRING_TAG: u64 = 0x7FFD_0000_0000_0000;
/// Upper-16-bit tag for symbol pointers.
pub const SYMBOL_TAG: u64 = 0x7FFE_0000_0000_0000;
/// Upper-16-bit tag for `BigInt` pointers.
pub const BIGINT_TAG: u64 = 0x7FFF_0000_0000_0000;
/// Mask extracting the upper 16 tag bits.
pub const TAG_MASK: u64 = 0xFFFF_0000_0000_0000;
/// Mask extracting the lower 48 pointer payload bits.
pub const POINTER_MASK: u64 = 0x0000_FFFF_FFFF_FFFF;
/// Minimum alignment in bytes for every heap cell.
pub const CELL_ALIGN: usize = 8;
/// Low-bit marker placed in a cell header word during moving GC forwarding (J2b).
pub const FORWARDING_BIT: usize = 1;
/// Low-bit marker (`bit 1`) placed in `LargeSpace`/`PermSpace` cell headers.
pub const IMMIX_PREFIX_SLAB_BIT: usize = 0x2;
/// Low-bit marker (`bit 2`) in a cell header word denoting a heap-allocated `ShapeCell` pointer.
pub const HEAP_SHAPE_BIT: usize = 0x4;

/// Size and alignment in bytes of every `ImmixSpace` block (32 `KiB`).
pub const IMMIX_BLOCK_SIZE: usize = 32 * 1024;
/// Bitmask aligning any address inside an `ImmixSpace` block down to its block base.
pub const IMMIX_BLOCK_MASK: usize = !(IMMIX_BLOCK_SIZE - 1);
/// Byte offset inside an `ImmixSpace` block header storing `*const BlockSideTable`.
pub const IMMIX_SIDE_TABLE_PTR_OFFSET: usize = 8;
/// Number of `u64` words in a per-block cell bitmap (`32 KiB / 8 / 64 = 64`).
pub const IMMIX_BITMAP_WORDS: usize = IMMIX_BLOCK_SIZE / CELL_ALIGN / 64;
/// Byte offset of `BlockSideTable::mark_bitmap` (`#[repr(C)]`).
pub const IMMIX_MARK_BITMAP_OFFSET: usize = 0;
/// Byte offset of `BlockSideTable::logged_bitmap` (`#[repr(C)]`).
pub const IMMIX_LOGGED_BITMAP_OFFSET: usize = IMMIX_BITMAP_WORDS * 8;

/// Byte size of the flat 4-word `ObjectHeader` prefix shared by JIT v2 JS objects.
pub const OBJECT_HEADER_SIZE: usize = 32;
/// Byte offset of `ObjectHeader::shape`.
pub const OBJECT_SHAPE_OFFSET: usize = 0;
/// Byte offset of `ObjectHeader::slots`.
pub const OBJECT_SLOTS_OFFSET: usize = 8;
/// Byte offset of `ObjectHeader::elements`.
pub const OBJECT_ELEMENTS_OFFSET: usize = 16;
/// Byte offset of `ObjectHeader::hash`.
pub const OBJECT_HASH_OFFSET: usize = 24;
/// Byte offset of `ObjectHeader::flags`.
pub const OBJECT_FLAGS_OFFSET: usize = 28;
/// Byte offset of the first in-object property slot in a plain `Ordinary` object.
pub const INOBJECT_SLOTS_OFFSET: usize = 32;
/// Byte offset of `SlotArrayCell::capacity` (`u32`).
pub const SLOT_ARRAY_CAPACITY_OFFSET: usize = 8;
/// Byte offset of `SlotArrayCell::used` (`u32`).
pub const SLOT_ARRAY_USED_OFFSET: usize = 12;
/// Byte offset of the first slot word in `SlotArrayCell`.
pub const SLOT_ARRAY_DATA_OFFSET: usize = 16;
/// Byte offset of `ArrayObjectCell::length` (`u32`).
pub const ARRAY_LENGTH_OFFSET: usize = 32;
/// Byte offset of `ArrayObjectCell::flags` (`u32`).
pub const ARRAY_FLAGS_OFFSET: usize = 36;
/// Byte offset of `ArrayBufferObjectCell::data_ptr` (`*mut u8`).
pub const ARRAY_BUFFER_DATA_OFFSET: usize = 32;
/// Byte offset of `ArrayBufferObjectCell::byte_length` (`usize`).
pub const ARRAY_BUFFER_BYTE_LENGTH_OFFSET: usize = 40;
/// Byte offset of `ArrayBufferObjectCell::max_byte_length` (`u64`, `u64::MAX` = fixed).
pub const ARRAY_BUFFER_MAX_BYTE_LENGTH_OFFSET: usize = 48;
/// Byte offset of `ArrayBufferObjectCell::ab_flags` (`u32`).
pub const ARRAY_BUFFER_FLAGS_OFFSET: usize = 56;
/// `ab_flags` bit: backing store has been detached.
pub const ARRAY_BUFFER_FLAG_DETACHED: u32 = 1 << 0;
/// `ab_flags` bit: backing store is externally owned host memory.
pub const ARRAY_BUFFER_FLAG_EXTERNAL: u32 = 1 << 1;
/// `ab_flags` bit: buffer is resizable (`max_byte_length != u64::MAX`).
pub const ARRAY_BUFFER_FLAG_RESIZABLE: u32 = 1 << 2;
/// Byte offset of `TypedArrayObjectCell::buffer` (`RawValue`).
pub const TYPED_ARRAY_BUFFER_OFFSET: usize = 32;
/// Byte offset of `TypedArrayObjectCell::byte_offset` (`u64`).
pub const TYPED_ARRAY_BYTE_OFFSET_OFFSET: usize = 40;
/// Byte offset of `TypedArrayObjectCell::array_length` (`u64`, `u64::MAX` = auto).
pub const TYPED_ARRAY_ARRAY_LENGTH_OFFSET: usize = 48;
/// Byte offset of `TypedArrayObjectCell::kind` (`u8`).
pub const TYPED_ARRAY_KIND_OFFSET: usize = 56;
/// Byte offset of `TypedArrayObjectCell::ta_flags` (`u8`).
pub const TYPED_ARRAY_FLAGS_OFFSET: usize = 57;
/// `ta_flags` bit: backing buffer is a `SharedArrayBuffer`.
pub const TYPED_ARRAY_FLAG_SHARED_BUFFER: u8 = 1 << 0;
/// `ta_flags` bit: view tracks its resizable buffer's length (`auto`).
pub const TYPED_ARRAY_FLAG_AUTO_LENGTH: u8 = 1 << 1;
/// Byte offset of `DataViewObjectCell::buffer` (`RawValue`).
pub const DATA_VIEW_BUFFER_OFFSET: usize = 32;
/// Byte offset of `DataViewObjectCell::byte_offset` (`u64`).
pub const DATA_VIEW_BYTE_OFFSET_OFFSET: usize = 40;
/// Byte offset of `DataViewObjectCell::byte_length` (`u64`, `u64::MAX` = auto).
pub const DATA_VIEW_BYTE_LENGTH_OFFSET: usize = 48;
/// Byte offset of `DataViewObjectCell::dv_flags` (`u32`).
pub const DATA_VIEW_FLAGS_OFFSET: usize = 56;
/// `dv_flags` bit: backing buffer is a `SharedArrayBuffer`.
pub const DATA_VIEW_FLAG_SHARED_BUFFER: u32 = 1 << 0;
/// `dv_flags` bit: view tracks its resizable buffer's length (`auto`).
pub const DATA_VIEW_FLAG_AUTO_LENGTH: u32 = 1 << 1;
/// Byte offset of `ElementsCell::capacity` (`u32`).
pub const ELEMENTS_CAPACITY_OFFSET: usize = 8;
/// Byte offset of `ElementsCell::flags` (`u32`).
pub const ELEMENTS_FLAGS_OFFSET: usize = 12;
/// Byte offset of the first element word in `ElementsCell`.
pub const ELEMENTS_DATA_OFFSET: usize = 16;
/// Byte offset of `StringCellHeader::len` (`u32`, code-unit length).
pub const STRING_CELL_LEN_OFFSET: usize = 8;
/// Byte offset of `StringCellHeader::flags_and_hash` (`u32`, bit 0 = UTF-16, high 31 bits = hash).
pub const STRING_CELL_FLAGS_OFFSET: usize = 12;
/// Byte offset of inline Latin-1 / UTF-16 code units in `StringCell`.
pub const STRING_CELL_DATA_OFFSET: usize = 16;
/// `StringCellHeader::flags_and_hash` bit 0: code units are UTF-16 (`u16`) instead of Latin-1 (`u8`).
pub const STRING_CELL_FLAG_UTF16: u32 = 1 << 0;
/// Byte offset of `JsStringVTable::len` (`usize`) from a raw `STRING_TAG` pointer (5 fn ptrs = 40).
pub const JS_STRING_LEN_OFFSET: usize = 40;
/// Byte offset of `JsStringVTable::kind` (`u8`) from a raw `STRING_TAG` pointer.
pub const JS_STRING_KIND_OFFSET: usize = 48;
/// `JsStringKind::Latin1Sequence` discriminant stored at `JS_STRING_KIND_OFFSET`.
pub const JS_STRING_KIND_LATIN1_SEQ: u8 = 0;
/// `JsStringKind::Static` discriminant stored at `JS_STRING_KIND_OFFSET`.
pub const JS_STRING_KIND_STATIC: u8 = 3;
/// Byte offset of inline Latin-1 bytes in a `SequenceString<u8>` (`STRING_TAG` + `Latin1Sequence`).
pub const JS_STRING_SEQ_DATA_OFFSET: usize = 64;
/// Byte offset of `StaticString::latin1_ptr` (`*const u8`, null for UTF-16).
pub const JS_STRING_STATIC_LATIN1_PTR_OFFSET: usize = 56;
/// Byte offset of `ShapeCell::instance_kind` (`&'static CellKind`).
pub const SHAPE_INSTANCE_KIND_OFFSET: usize = 8;
/// Byte offset of `ShapeCell::prototype` (`Cell<RawValue>`).
pub const SHAPE_PROTOTYPE_OFFSET: usize = 16;
/// Byte offset of `ShapeCell::flags` (`Cell<ShapeFlags>` / `u32`).
pub const SHAPE_FLAGS_OFFSET: usize = 56;
/// Byte offset of `ShapeCell::instance_type` (`InstanceType` / `u8`).
pub const SHAPE_INSTANCE_TYPE_OFFSET: usize = 76;
/// Byte offset of `ShapeCell::elements_kind` (`ElementsKind` / `u8`).
pub const SHAPE_ELEMENTS_KIND_OFFSET: usize = 77;
/// Byte offset of `NameDictionaryHeader::bucket_cap` (`u32`).
pub const NAME_DICT_BUCKET_CAP_OFFSET: usize = 8;
/// Byte offset of `NameDictionaryHeader::len` (`Cell<u32>`).
pub const NAME_DICT_LEN_OFFSET: usize = 16;
/// Byte size of `NameDictionaryHeader` before the open-addressing bucket table.
pub const NAME_DICT_HEADER_SIZE: usize = 32;
/// Byte size of each `NameDictEntry` following the bucket table.
pub const NAME_DICT_ENTRY_SIZE: usize = 24;
/// Byte offset of `NameDictEntry::key` (`Cell<RawValue>`).
pub const NAME_DICT_ENTRY_KEY_OFFSET: usize = 0;
/// Byte offset of `NameDictEntry::value` (`TracedValue`).
pub const NAME_DICT_ENTRY_VALUE_OFFSET: usize = 8;
/// Byte offset of `NameDictEntry::attributes` (`Cell<u32>`).
pub const NAME_DICT_ENTRY_ATTRS_OFFSET: usize = 20;
/// Bitmask matching `SlotAttributes::GET | SlotAttributes::SET` (accessor descriptors).
pub const SLOT_ATTR_ACCESSOR_MASK: u32 = 0b0001_1000;
/// Maximum native self-recursion depth before T2 `CallSelf` deoptimizes to T1.
pub const MAX_T2_SELF_RECURSION: u32 = 512;

/// Byte offset of `FunctionObjectCell::sfi` (`Cell<RawValue>`).
pub const FUNCTION_SFI_OFFSET: usize = 32;
/// Byte offset of `FunctionObjectCell::context` (`Cell<RawValue>`).
pub const FUNCTION_CONTEXT_OFFSET: usize = 40;
/// Byte offset of `FunctionObjectCell::feedback_cell` (`Cell<RawValue>`).
pub const FUNCTION_FEEDBACK_CELL_OFFSET: usize = 48;
/// Byte offset of `FunctionObjectCell::entry` (`Cell<usize>`).
pub const FUNCTION_ENTRY_OFFSET: usize = 56;
/// Byte offset of `FunctionObjectCell::initial_shape` (`Cell<RawValue>`).
pub const FUNCTION_INITIAL_SHAPE_OFFSET: usize = 64;
/// Byte offset of `FunctionObjectCell::home_object` (`Cell<RawValue>`).
pub const FUNCTION_HOME_OBJECT_OFFSET: usize = 72;
/// Byte size of the flat JIT-visible prefix of `FunctionObjectCell` (`+0..80`).
pub const FUNCTION_FLAT_PREFIX_SIZE: usize = 80;

/// Byte offset of `SharedFunctionInfo::bytecode` (`Cell<RawValue>`).
pub const SFI_BYTECODE_OFFSET: usize = 8;
/// Byte offset of `SharedFunctionInfo::feedback_metadata` (`Cell<RawValue>`).
pub const SFI_FEEDBACK_METADATA_OFFSET: usize = 16;
/// Byte offset of `SharedFunctionInfo::baseline_code` (`Cell<RawValue>`).
pub const SFI_BASELINE_CODE_OFFSET: usize = 24;
/// Byte offset of `SharedFunctionInfo::length` (`u16`).
pub const SFI_LENGTH_OFFSET: usize = 32;
/// Byte offset of `SharedFunctionInfo::formal_count` (`u16`).
pub const SFI_FORMAL_COUNT_OFFSET: usize = 34;
/// Byte offset of `SharedFunctionInfo::expected_properties` (`Cell<u16>`).
pub const SFI_EXPECTED_PROPERTIES_OFFSET: usize = 36;
/// Byte offset of `SharedFunctionInfo::kind` (`FunctionKind`).
pub const SFI_KIND_OFFSET: usize = 38;
/// Byte offset of `SharedFunctionInfo::tier` (`Cell<TierState>`).
pub const SFI_TIER_OFFSET: usize = 39;
/// Byte offset of `SharedFunctionInfo::flags` (`Cell<SfiFlags>`).
pub const SFI_FLAGS_OFFSET: usize = 40;
/// Byte offset of `SharedFunctionInfo::deopt_count` (`Cell<u16>`).
pub const SFI_DEOPT_COUNT_OFFSET: usize = 44;
/// Byte offset of `SharedFunctionInfo::opt_attempts` (`Cell<u16>`).
pub const SFI_OPT_ATTEMPTS_OFFSET: usize = 46;
/// Fixed byte size of `SharedFunctionInfo`.
pub const SFI_SIZE: usize = 48;

/// Byte offset of `ContextHeader::parent` (`Cell<RawValue>`).
pub const CONTEXT_PARENT_OFFSET: usize = 8;
/// Byte offset of `ContextHeader::length` (`u32`).
pub const CONTEXT_LENGTH_OFFSET: usize = 16;
/// Byte offset of `ContextHeader::flags` (`Cell<u32>`).
pub const CONTEXT_FLAGS_OFFSET: usize = 20;
/// Byte offset of the first `TracedValue` slot in `ContextCell`.
pub const CONTEXT_SLOTS_OFFSET: usize = 24;
/// `ContextHeader::flags` bit: dynamic `eval` may have added bindings to this scope chain.
pub const CONTEXT_FLAG_POISONED: u32 = 1 << 0;

/// Byte offset of `FrameHeader::caller_fp` (`*mut u64`, null at entry frames).
pub const FRAME_CALLER_FP_OFFSET: usize = 0;
/// Byte offset of `FrameHeader::return_pc` (`u32`).
pub const FRAME_RETURN_PC_OFFSET: usize = 8;
/// Byte offset of `FrameHeader::argc` (`u32`).
pub const FRAME_ARGC_OFFSET: usize = 12;
/// Byte offset of `FrameHeader::function` (`RawValue`).
pub const FRAME_FUNCTION_OFFSET: usize = 16;
/// Byte offset of `FrameHeader::context` (`RawValue`).
pub const FRAME_CONTEXT_OFFSET: usize = 24;
/// Byte offset of `FrameHeader::new_target` (`RawValue`).
pub const FRAME_NEW_TARGET_OFFSET: usize = 32;
/// Byte offset of `FrameHeader::feedback` (`RawValue`).
pub const FRAME_FEEDBACK_OFFSET: usize = 40;
/// Byte offset of `FrameHeader::bytecode` (`RawValue`).
pub const FRAME_BYTECODE_OFFSET: usize = 48;
/// Byte offset of `FrameHeader::pc` (`u32`).
pub const FRAME_PC_OFFSET: usize = 56;
/// Byte offset of `FrameHeader::flags` (`FrameHeaderFlags` / `u32`).
pub const FRAME_FLAGS_OFFSET: usize = 60;
/// Byte offset of `FrameHeader::arg_slots` (`u32`, total argument slots below `this`).
pub const FRAME_ARG_SLOTS_OFFSET: usize = 64;
/// Byte offset of `FrameHeader::reg_count` (`u32`, register slots above the header).
pub const FRAME_REG_COUNT_OFFSET: usize = 68;
/// Fixed byte size of `FrameHeader` (`72` bytes = `9` 64-bit words).
pub const FRAME_HEADER_SIZE: usize = 72;
/// Number of 64-bit value words occupied by `FrameHeader`.
pub const FRAME_HEADER_WORDS: usize = FRAME_HEADER_SIZE / CELL_ALIGN;
/// Signed byte offset from `fp` to the frame's `this` slot (`fp - 1` word).
pub const FRAME_THIS_OFFSET: isize = -8;
/// Signed byte offset from `fp` to `args[0]` (`fp - 2` words; `args[i]` sits at `fp - 16 - i * 8`).
pub const FRAME_ARG0_OFFSET: isize = -16;
/// Signed byte offset from `fp` to `registers[0]` (`fp + FRAME_HEADER_SIZE`).
pub const FRAME_REG0_OFFSET: isize = FRAME_HEADER_SIZE.cast_signed();

/// Byte offset of `FeedbackCell::vector` (`Cell<RawValue>`).
pub const FEEDBACK_CELL_VECTOR_OFFSET: usize = 8;
/// Byte offset of `FeedbackCell::closure_count` (`Cell<u32>`).
pub const FEEDBACK_CELL_CLOSURE_COUNT_OFFSET: usize = 16;
/// Byte offset of `FeedbackCell::flags` (`Cell<u32>`).
pub const FEEDBACK_CELL_FLAGS_OFFSET: usize = 20;
/// Fixed byte size of `FeedbackCell`.
pub const FEEDBACK_CELL_SIZE: usize = 24;

/// Byte offset of `FeedbackVectorHeader::sfi` (`Cell<RawValue>`).
pub const FEEDBACK_VECTOR_SFI_OFFSET: usize = 8;
/// Byte offset of `FeedbackVectorHeader::optimized_code` (`WeakSlot`).
pub const FEEDBACK_VECTOR_OPTIMIZED_OFFSET: usize = 16;
/// Byte offset of `FeedbackVectorHeader::osr_code` (`WeakSlot`).
pub const FEEDBACK_VECTOR_OSR_OFFSET: usize = 24;
/// Byte offset of `FeedbackVectorHeader::budget` (`Cell<i32>`).
pub const FEEDBACK_VECTOR_BUDGET_OFFSET: usize = 32;
/// Byte offset of `FeedbackVectorHeader::invocation_count` (`Cell<u32>`).
pub const FEEDBACK_VECTOR_INVOCATIONS_OFFSET: usize = 36;
/// Byte offset of `FeedbackVectorHeader::profiler_ticks` (`Cell<u16>`).
pub const FEEDBACK_VECTOR_TICKS_OFFSET: usize = 40;
/// Byte offset of `FeedbackVectorHeader::flags` (`Cell<u16>`).
pub const FEEDBACK_VECTOR_FLAGS_OFFSET: usize = 42;
/// Byte offset of `FeedbackVectorHeader::slot_count` (`u32`).
pub const FEEDBACK_VECTOR_SLOT_COUNT_OFFSET: usize = 44;
/// Byte offset of `FeedbackVectorHeader::epoch` (`Cell<u64>`).
pub const FEEDBACK_VECTOR_EPOCH_OFFSET: usize = 48;
/// Byte offset of the first inline `FeedbackSlotEntry` in `FeedbackVector`.
pub const FEEDBACK_VECTOR_SLOTS_OFFSET: usize = 56;

/// Byte offset of `FeedbackSlotEntry::strong` (`Cell<RawValue>`).
pub const FEEDBACK_SLOT_STRONG_OFFSET: usize = 0;
/// Byte offset of `FeedbackSlotEntry::weak` (`WeakSlot`).
pub const FEEDBACK_SLOT_WEAK_OFFSET: usize = 8;
/// Byte offset of `FeedbackSlotEntry::kind` (`u8`).
pub const FEEDBACK_SLOT_KIND_OFFSET: usize = 16;
/// Byte offset of `FeedbackSlotEntry::bits` (`Cell<u8>`).
pub const FEEDBACK_SLOT_BITS_OFFSET: usize = 17;
/// Byte offset of `FeedbackSlotEntry::aux` (`Cell<u16>`).
pub const FEEDBACK_SLOT_AUX_OFFSET: usize = 18;
/// Byte offset of `FeedbackSlotEntry::count` (`Cell<u32>`).
pub const FEEDBACK_SLOT_COUNT_OFFSET: usize = 20;
/// Fixed byte size of each inline `FeedbackSlotEntry`.
pub const FEEDBACK_SLOT_SIZE: usize = 24;

/// Monotonic operand type bits recorded at binary arithmetic feedback slots.
/// Bit positions match `boa_mir::snapshot::TypeBits` 1:1.
pub mod type_bits {
    /// Observed an `Int32` operand or result.
    pub const INT32: u8 = 1 << 0;
    /// Observed a `Float64` operand or result.
    pub const DOUBLE: u8 = 1 << 1;
    /// Observed a `String` operand.
    pub const STRING: u8 = 1 << 2;
    /// Observed a `BigInt` operand.
    pub const BIGINT: u8 = 1 << 3;
    /// Observed another operand type (boolean, null, undefined, symbol, object).
    pub const OTHER: u8 = 1 << 4;
    /// Observed an `Int32` arithmetic overflow promoted to `Float64`.
    pub const INT32_OVERFLOWED: u8 = 1 << 5;
}

/// Monotonic operand type bits recorded at comparison feedback slots.
/// Bit positions match `boa_mir::snapshot::CompareBits` 1:1.
pub mod compare_bits {
    /// Observed an `Int32` operand.
    pub const INT32: u8 = 1 << 0;
    /// Observed a `Float64` operand.
    pub const NUMBER: u8 = 1 << 1;
    /// Observed a `String` operand.
    pub const STRING: u8 = 1 << 2;
    /// Observed a `Symbol` operand.
    pub const SYMBOL: u8 = 1 << 3;
    /// Observed an `Object` (receiver) operand.
    pub const RECEIVER: u8 = 1 << 4;
    /// Observed `null` or `undefined`.
    pub const NULLISH: u8 = 1 << 5;
    /// Observed another operand type (boolean, `BigInt`).
    pub const OTHER: u8 = 1 << 6;
}

/// Monotonic `FeedbackVector` state flags stored at `FEEDBACK_VECTOR_FLAGS_OFFSET`.
pub mod feedback_flags {
    /// T2 compilation job is queued or active for this vector.
    pub const T2_QUEUED: u16 = 1 << 0;
    /// T2 compilation failed permanently for this function.
    pub const T2_FAILED: u16 = 1 << 1;
    /// Speculation disabled after excessive deoptimizations.
    pub const NO_SPECULATION: u16 = 1 << 2;
    /// T2 OSR compilation job is queued or active.
    pub const OSR_QUEUED: u16 = 1 << 3;
    /// T2 OSR compilation failed permanently for this vector.
    pub const OSR_FAILED: u16 = 1 << 4;
}

/// Call feedback polymorphism state stored in `FeedbackSlotEntry::bits` for `Call` slots.
pub mod call_state {
    /// No callee observed yet.
    pub const UNINITIALIZED: u8 = 0;
    /// Single `FunctionObject` target observed (`weak` holds the function cell).
    pub const MONOMORPHIC_FN: u8 = 1;
    /// Multiple closures of the same `SharedFunctionInfo` observed (`weak` holds an example closure).
    pub const MONOMORPHIC_SFI: u8 = 2;
    /// Multiple unrelated callees or non-JS callees observed.
    pub const MEGAMORPHIC: u8 = 3;
    /// 2–4 distinct `SharedFunctionInfo` JS closures observed (`strong` holds `PolyCallCell`).
    pub const POLYMORPHIC: u8 = 4;
}

/// Kind tag for each slot registered in `FeedbackMetadata` and stored in `FeedbackSlotEntry::kind`.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[allow(missing_docs)]
pub enum FeedbackSlotKind {
    BinaryOp = 0,
    Compare = 1,
    Call = 2,
    Ic = 3,
    Literal = 4,
    ForIn = 5,
    TypeOf = 6,
    Closure = 7,
}

impl FeedbackSlotKind {
    /// Decodes a raw `u8` tag into [`FeedbackSlotKind`].
    #[must_use]
    pub const fn from_u8(raw: u8) -> Option<Self> {
        match raw {
            0 => Some(Self::BinaryOp),
            1 => Some(Self::Compare),
            2 => Some(Self::Call),
            3 => Some(Self::Ic),
            4 => Some(Self::Literal),
            5 => Some(Self::ForIn),
            6 => Some(Self::TypeOf),
            7 => Some(Self::Closure),
            _ => None,
        }
    }
}

/// Polymorphism state of an inline-cache slot (matches `boa_mir::snapshot::IcState`).
#[repr(u8)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
#[allow(missing_docs)]
pub enum FeedbackIcState {
    #[default]
    Uninitialized = 0,
    Monomorphic = 1,
    Polymorphic = 2,
    Megamorphic = 3,
}

impl FeedbackIcState {
    /// Decodes a raw `u8` state byte into [`FeedbackIcState`].
    #[must_use]
    pub const fn from_u8(raw: u8) -> Self {
        match raw {
            1 => Self::Monomorphic,
            2 => Self::Polymorphic,
            3 => Self::Megamorphic,
            _ => Self::Uninitialized,
        }
    }
}

/// Coarse runtime classification stored on `ShapeCell` to dispatch object internal methods.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[allow(missing_docs)]
pub enum InstanceType {
    Ordinary = 0,
    Array = 1,
    Function = 2,
    BoundFunction = 3,
    TypedArray = 4,
    ArrayBuffer = 5,
    DataView = 6,
    StringObject = 7,
    RegExp = 8,
    Date = 9,
    Map = 10,
    Set = 11,
    Promise = 12,
    Generator = 13,
    Proxy = 14,
    Host = 15,
    Boxed = 16,
}

/// Representation tag for an object's indexed element backing store.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[allow(missing_docs)]
pub enum ElementsKind {
    Empty = 0,
    PackedInt32 = 1,
    HoleyInt32 = 2,
    PackedNumber = 3,
    HoleyNumber = 4,
    PackedAny = 5,
    HoleyAny = 6,
    Dictionary = 7,
    TypedInt8 = 8,
    TypedUint8 = 9,
    TypedUint8Clamped = 10,
    TypedInt16 = 11,
    TypedUint16 = 12,
    TypedInt32 = 13,
    TypedUint32 = 14,
    TypedFloat16 = 15,
    TypedFloat32 = 16,
    TypedFloat64 = 17,
    TypedBigInt64 = 18,
    TypedBigUint64 = 19,
}

impl ElementsKind {
    /// Returns `true` for a packed (hole-free) dense JS elements store.
    #[must_use]
    pub const fn is_packed(self) -> bool {
        matches!(
            self,
            Self::PackedInt32 | Self::PackedNumber | Self::PackedAny
        )
    }

    /// Returns `true` for a holey dense JS elements store.
    #[must_use]
    pub const fn is_holey(self) -> bool {
        matches!(self, Self::HoleyInt32 | Self::HoleyNumber | Self::HoleyAny)
    }

    /// Returns `true` for any `TypedArray` backing view.
    #[must_use]
    pub const fn is_typed(self) -> bool {
        (self as u8) >= (Self::TypedInt8 as u8)
    }
}

macro_rules! define_u32_flags {
    ($(#[$meta:meta])* pub struct $name:ident { $(const $fname:ident = $fval:expr;)* }) => {
        $(#[$meta])*
        #[repr(transparent)]
        #[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
        pub struct $name(u32);
        #[allow(missing_docs)]
        impl $name {
            pub const EMPTY: Self = Self(0);
            $(pub const $fname: Self = Self($fval);)*
            pub const ALL: Self = Self(0 $(| $fval)*);
            #[must_use] pub const fn bits(self) -> u32 { self.0 }
            #[must_use] pub const fn from_bits_truncate(bits: u32) -> Self { Self(bits & Self::ALL.0) }
            #[must_use] pub const fn from_bits_retain(bits: u32) -> Self { Self(bits) }
            #[must_use] pub const fn is_empty(self) -> bool { self.0 == 0 }
            #[must_use] pub const fn contains(self, other: Self) -> bool { (self.0 & other.0) == other.0 }
            #[must_use] pub const fn union(self, other: Self) -> Self { Self(self.0 | other.0) }
            #[must_use] pub const fn difference(self, other: Self) -> Self { Self(self.0 & !other.0) }
        }
        impl core::ops::BitOr for $name {
            type Output = Self;
            fn bitor(self, rhs: Self) -> Self { Self(self.0 | rhs.0) }
        }
        impl core::ops::BitOrAssign for $name {
            fn bitor_assign(&mut self, rhs: Self) { self.0 |= rhs.0; }
        }
        impl core::ops::BitAnd for $name {
            type Output = Self;
            fn bitand(self, rhs: Self) -> Self { Self(self.0 & rhs.0) }
        }
        impl core::ops::BitAndAssign for $name {
            fn bitand_assign(&mut self, rhs: Self) { self.0 &= rhs.0; }
        }
    };
}

define_u32_flags! {
    /// Per-instance 32-bit flag word stored in `ObjectHeader::flags`.
    pub struct ObjectFlags {
        const NOT_EXTENSIBLE = 1 << 0;
        const SEALED = 1 << 1;
        const FROZEN = 1 << 2;
        const IS_HTML_DDA = 1 << 3;
        const HAS_PRIVATE_ELEMENTS = 1 << 4;
        const IS_PROTOTYPE = 1 << 5;
        const WATCHED = 1 << 6;
        const IMMUTABLE_PROTO = 1 << 7;
        // Set lazily once any external RC leaf (`String`/`Symbol`/`BigInt`) is stored in an
        // in-object slot so only RC-bearing objects register GC finalizers.
        const HAS_RC_FINALIZER = 1 << 8;
    }
}

define_u32_flags! {
    /// Per-shape 32-bit flag word stored in `ShapeCell::flags`.
    pub struct ShapeFlags {
        const DICTIONARY = 1 << 0;
        const PROTOTYPE_SHAPE = 1 << 1;
        const NOT_EXTENSIBLE = 1 << 2;
        const SEALED = 1 << 3;
        const FROZEN = 1 << 4;
        const WATCHED = 1 << 5;
        const DEPRECATED = 1 << 6;
        const STABLE = 1 << 7;
    }
}

/// Execution tier state stored on `SharedFunctionInfo::tier`.
#[repr(u8)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum TierState {
    /// Executing in the T0 bytecode interpreter.
    #[default]
    Interpreted = 0,
    /// Executing in the T1 baseline template JIT.
    Baseline = 1,
    /// Executing in the T2 optimizing JIT.
    Optimized = 2,
    /// T1 baseline compilation failed or was disabled for this function.
    BaselineFailed = 3,
    /// T2 optimizing compilation failed or hit the retry limit.
    OptimizedFailed = 4,
}

/// ECMAScript function kind stored on `SharedFunctionInfo::kind`.
#[repr(u8)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum FunctionKind {
    /// Ordinary function declaration or expression.
    #[default]
    Normal = 0,
    /// Arrow function (`=>`) with lexical `this`.
    Arrow = 1,
    /// Concise method, getter, or setter without a `"prototype"` property.
    Method = 2,
    /// Base class constructor (`class C {}`).
    BaseConstructor = 3,
    /// Derived class constructor (`class D extends B {}`).
    DerivedConstructor = 4,
    /// Generator function (`function*`).
    Generator = 5,
    /// Async function (`async function`).
    Async = 6,
    /// Async generator function (`async function*`).
    AsyncGenerator = 7,
}

define_u32_flags! {
    /// Per-`SharedFunctionInfo` 32-bit flag word stored in `SharedFunctionInfo::flags`.
    pub struct SfiFlags {
        const STRICT = 1 << 0;
        const HAS_BINDING_IDENTIFIER = 1 << 1;
        const IS_CLASS_CONSTRUCTOR = 1 << 2;
        const IN_CLASS_FIELD_INITIALIZER = 1 << 3;
        const IS_DERIVED_CONSTRUCTOR = 1 << 4;
        const IS_ASYNC = 1 << 5;
        const IS_GENERATOR = 1 << 6;
        const HAS_PROTOTYPE_PROPERTY = 1 << 7;
        const HAS_FUNCTION_SCOPE = 1 << 8;
        const IS_LAZY = 1 << 9;
        const LEXICAL_THIS = 1 << 10;
        // Set whenever compiled T1/T2 code for this SFI runs; cleared on GC aging.
        const JIT_USED_RECENTLY = 1 << 11;
        // Set after one idle GC cycle without execution; a second idle cycle flushes JIT code.
        const JIT_AGE_OLD = 1 << 12;
        // Baseline compilation was deferred solely by a full executable-memory budget and may
        // retry once cold-code flushing frees slab capacity.
        const JIT_BUDGET_DEFERRED = 1 << 13;
    }
}

define_u32_flags! {
    /// Per-frame 32-bit flag word stored in `FrameHeader::flags`.
    pub struct FrameHeaderFlags {
        const CONSTRUCT = 1 << 0;
        const ENTRY = 1 << 1;
        const BASELINE = 1 << 2;
        const EXIT_EARLY = 1 << 3;
        const THIS_VALUE_CACHED = 1 << 4;
    }
}

/// Classification of a NaN-boxed [`RawValue`].
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ValueTag {
    /// IEEE-754 double (including canonical `NaN` and infinities).
    Float64 = 0,
    /// Signed 32-bit integer stored inline in the low 32 bits.
    Int32 = 1,
    /// JavaScript boolean (`true` or `false`).
    Bool = 2,
    /// JavaScript `null`.
    Null = 3,
    /// JavaScript `undefined`.
    Undefined = 4,
    /// Internal hole sentinel for TDZ and sparse arrays.
    Hole = 5,
    /// Pointer to a GC-managed object cell.
    Object = 6,
    /// Pointer to a string representation.
    String = 7,
    /// Pointer to a symbol representation.
    Symbol = 8,
    /// Pointer to a `BigInt` representation.
    BigInt = 9,
    /// Pointer to a GC-managed compact in-heap `StringCell` (no external RC / no finalizer).
    HeapString = 10,
}

/// NaN-boxed 64-bit value shared across the heap, JS stack frames, and JIT code.
#[repr(transparent)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct RawValue(u64);

impl RawValue {
    /// Encoded `null`.
    pub const NULL: Self = Self(NULL_BITS);
    /// Encoded `undefined`.
    pub const UNDEFINED: Self = Self(UNDEFINED_BITS);
    /// Encoded internal hole sentinel.
    pub const HOLE: Self = Self(HOLE_BITS);
    /// Encoded `false`.
    pub const FALSE: Self = Self(FALSE_BITS);
    /// Encoded `true`.
    pub const TRUE: Self = Self(TRUE_BITS);
    /// Encoded canonical `NaN`.
    pub const NAN: Self = Self(CANONICAL_NAN);

    /// Wraps raw 64-bit payload bits without validating the tag.
    #[must_use]
    pub const fn from_bits(bits: u64) -> Self {
        Self(bits)
    }

    /// Returns the underlying 64-bit representation.
    #[must_use]
    pub const fn to_bits(self) -> u64 {
        self.0
    }

    /// Encodes a 32-bit signed integer.
    #[must_use]
    pub const fn from_i32(value: i32) -> Self {
        #[allow(clippy::cast_sign_loss)]
        Self(INT32_TAG | (value as u32 as u64))
    }

    /// Encodes an IEEE-754 double, canonicalizing all `NaN` payloads so they cannot forge tags.
    #[must_use]
    pub const fn from_f64(value: f64) -> Self {
        if value.is_nan() {
            Self::NAN
        } else {
            Self(value.to_bits())
        }
    }

    /// Encodes a boolean.
    #[must_use]
    pub const fn from_bool(value: bool) -> Self {
        if value { Self::TRUE } else { Self::FALSE }
    }

    /// Encodes an aligned non-null 48-bit pointer with the given pointer tag.
    #[must_use]
    const fn from_tagged_addr(tag: u64, addr: usize) -> Option<Self> {
        let bits = addr as u64;
        if bits == 0 || (bits & !POINTER_MASK) != 0 || (addr & (CELL_ALIGN - 1)) != 0 {
            return None;
        }
        Some(Self(tag | bits))
    }

    /// Encodes a heap object cell address.
    #[must_use]
    pub const fn from_object_addr(addr: usize) -> Option<Self> {
        Self::from_tagged_addr(OBJECT_TAG, addr)
    }

    /// Encodes a GC-managed in-heap `StringCell` address.
    #[must_use]
    pub const fn from_heap_string_addr(addr: usize) -> Option<Self> {
        Self::from_tagged_addr(HEAP_STRING_TAG, addr)
    }

    /// Encodes a GC-managed cell address preserving `tag_bits` (`OBJECT_TAG` or `HEAP_STRING_TAG`).
    #[must_use]
    pub const fn from_gc_tagged_addr(tag_bits: u64, addr: usize) -> Option<Self> {
        debug_assert!(tag_bits == OBJECT_TAG || tag_bits == HEAP_STRING_TAG);
        Self::from_tagged_addr(tag_bits, addr)
    }

    /// Encodes a string pointer address.
    #[must_use]
    pub const fn from_string_addr(addr: usize) -> Option<Self> {
        Self::from_tagged_addr(STRING_TAG, addr)
    }

    /// Encodes a non-null 48-bit symbol pointer or tagged well-known symbol address.
    ///
    /// Well-known `JsSymbol` pointers may use low tag bits, so this constructor validates non-zero
    /// 48-bit width without requiring [`CELL_ALIGN`] alignment.
    #[must_use]
    pub const fn from_symbol_addr(addr: usize) -> Option<Self> {
        let bits = addr as u64;
        if bits == 0 || (bits & !POINTER_MASK) != 0 {
            return None;
        }
        Some(Self(SYMBOL_TAG | bits))
    }

    /// Encodes a `BigInt` pointer address.
    #[must_use]
    pub const fn from_bigint_addr(addr: usize) -> Option<Self> {
        Self::from_tagged_addr(BIGINT_TAG, addr)
    }

    /// Classifies this value into its [`ValueTag`].
    #[must_use]
    pub const fn tag(self) -> ValueTag {
        match self.0 & TAG_MASK {
            INT32_TAG => ValueTag::Int32,
            BOOLEAN_TAG => ValueTag::Bool,
            OTHER_TAG => match self.0 {
                NULL_BITS => ValueTag::Null,
                UNDEFINED_BITS => ValueTag::Undefined,
                HOLE_BITS => ValueTag::Hole,
                _ => ValueTag::Float64,
            },
            OBJECT_TAG => ValueTag::Object,
            HEAP_STRING_TAG => ValueTag::HeapString,
            STRING_TAG => ValueTag::String,
            SYMBOL_TAG => ValueTag::Symbol,
            BIGINT_TAG => ValueTag::BigInt,
            _ => ValueTag::Float64,
        }
    }

    /// Returns `true` if this value holds a tagged pointer (GC cell, string, symbol, or `BigInt`).
    #[must_use]
    pub const fn is_pointer(self) -> bool {
        let t = self.0 & TAG_MASK;
        t == HEAP_STRING_TAG || (t >= OBJECT_TAG && t <= BIGINT_TAG)
    }

    /// Returns `true` if this value holds a heap object cell pointer (`OBJECT_TAG`).
    #[must_use]
    pub const fn is_object(self) -> bool {
        (self.0 & TAG_MASK) == OBJECT_TAG
    }

    /// Returns `true` if this value holds a GC-managed in-heap `StringCell` pointer.
    #[must_use]
    pub const fn is_heap_string(self) -> bool {
        (self.0 & TAG_MASK) == HEAP_STRING_TAG
    }

    /// Returns `true` if this value holds any GC-managed cell pointer (`OBJECT_TAG` or
    /// `HEAP_STRING_TAG`) that must be traced, relocated, and write-barriered by `boa_heap`.
    #[must_use]
    pub const fn is_gc_cell(self) -> bool {
        let t = self.0 & TAG_MASK;
        t == OBJECT_TAG || t == HEAP_STRING_TAG
    }

    /// Returns `true` if this value holds any string representation (`STRING_TAG` or
    /// `HEAP_STRING_TAG`).
    #[must_use]
    pub const fn is_any_string(self) -> bool {
        let t = self.0 & TAG_MASK;
        t == STRING_TAG || t == HEAP_STRING_TAG
    }

    /// Returns `true` if this value is the internal `HOLE` sentinel.
    #[must_use]
    pub const fn is_hole(self) -> bool {
        self.0 == HOLE_BITS
    }

    /// Extracts an inline `i32` if tagged as [`ValueTag::Int32`].
    #[must_use]
    pub const fn as_i32(self) -> Option<i32> {
        if (self.0 & TAG_MASK) == INT32_TAG {
            #[allow(clippy::cast_possible_truncation)]
            Some((self.0 as u32).cast_signed())
        } else {
            None
        }
    }

    /// Extracts a double if tagged as [`ValueTag::Float64`].
    #[must_use]
    pub const fn as_f64(self) -> Option<f64> {
        if matches!(self.tag(), ValueTag::Float64) {
            Some(f64::from_bits(self.0))
        } else {
            None
        }
    }

    /// Extracts a boolean if tagged as [`ValueTag::Bool`].
    #[must_use]
    pub const fn as_bool(self) -> Option<bool> {
        match self.0 {
            FALSE_BITS => Some(false),
            TRUE_BITS => Some(true),
            _ => None,
        }
    }

    /// Extracts the 48-bit address if this value carries a tagged pointer.
    #[must_use]
    pub const fn as_pointer_addr(self) -> Option<usize> {
        if self.is_pointer() {
            #[allow(clippy::cast_possible_truncation)]
            Some((self.0 & POINTER_MASK) as usize)
        } else {
            None
        }
    }
}

/// Fast-path bump-pointer allocation window embedded inside [`JitContext`].
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Bump {
    /// Address of the next free byte (8-byte aligned).
    pub cursor: usize,
    /// Exclusive upper bound of the current contiguous free line range.
    pub limit: usize,
}

/// Static read-only zero byte used as the default [`JitContext::requests_flags_ptr`] when no
/// host interrupt or sampling handle is attached to the VM.
pub static ZERO_REQUEST_FLAG: u8 = 0;

/// Machine-code-visible execution state shared between the runtime and JIT tiers.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct JitContext {
    /// Bump allocation cursor and limit for inline allocation fast paths.
    pub bump: Bump,
    /// Allocation budget threshold for triggering minor GC.
    pub young_limit: usize,
    /// Base address of the GC side table metadata (reserved for J2 write barriers).
    pub side_table_base: usize,
    /// Mask aligning a cell address down to its Immix block start.
    pub block_mask: usize,
    /// Exclusive upper bound of the JS stack.
    pub stack_limit: usize,
    /// Pointer to the `[*const u8; RuntimeFn::COUNT]` table of `extern "C"` runtime helpers.
    pub runtime_table: usize,
    /// Pointer to the deoptimization value buffer filled by T2 guard exits.
    pub deopt_buf: usize,
    /// Pointer to the active `CodeCell` constant pool (`[RawValue]`).
    pub const_pool: usize,
    /// Pointer to the active `CodeCell`'s invalidation byte (`u8`, non-zero when invalidated).
    pub code_invalidated: usize,
    /// Non-zero when a JavaScript exception is pending on the context.
    pub pending_exception: u8,
    /// Non-zero when an interrupt, GC safepoint, or termination was requested.
    pub interrupt_flag: u8,
    /// Current native self-recursion depth for T2 `Op::CallSelf`.
    pub self_depth: u32,
    /// Native entry pointer of the active T2 `OptCode` for direct `Op::CallSelf` recursion.
    pub self_entry: usize,
    /// Pointer to the active VM's `Requests::flags` byte (`AtomicU8`), or [`ZERO_REQUEST_FLAG`]
    /// when no host interrupt or profiler handle is attached.
    pub requests_flags_ptr: usize,
    /// Pointer to the 256-entry table of immortal `PermSpace` 1-byte Latin-1 `StringCell` raw
    /// values (`HEAP_STRING_TAG`), or `0` if not yet initialized.
    pub perm_latin1_chars: usize,
    /// Secondary value written by single-call paired iterator helpers (e.g. `Map` `[k, v]` entry
    /// stepping) so T2 loads `value` directly from `JitContext` without a second FFI call.
    pub iter_second_val: u64,
}

impl Default for JitContext {
    #[inline]
    fn default() -> Self {
        Self {
            bump: Bump::default(),
            young_limit: 0,
            side_table_base: 0,
            block_mask: 0,
            stack_limit: 0,
            runtime_table: 0,
            deopt_buf: 0,
            const_pool: 0,
            code_invalidated: 0,
            pending_exception: 0,
            interrupt_flag: 0,
            self_depth: 0,
            self_entry: 0,
            requests_flags_ptr: core::ptr::from_ref(&ZERO_REQUEST_FLAG) as usize,
            perm_latin1_chars: 0,
            iter_second_val: UNDEFINED_BITS,
        }
    }
}

/// Fixed byte offsets of [`JitContext`] and [`Bump`] fields checked at compile time.
pub mod jit_context_offsets {
    use super::{Bump, JitContext, offset_of};

    /// Byte offset of `Bump::cursor`.
    pub const BUMP_CURSOR: usize = offset_of!(Bump, cursor);
    /// Byte offset of `Bump::limit`.
    pub const BUMP_LIMIT: usize = offset_of!(Bump, limit);
    /// Byte offset of `JitContext::bump`.
    pub const BUMP: usize = offset_of!(JitContext, bump);
    /// Byte offset of `JitContext::bump.cursor`.
    pub const CURSOR: usize = BUMP + BUMP_CURSOR;
    /// Byte offset of `JitContext::bump.limit`.
    pub const LIMIT: usize = BUMP + BUMP_LIMIT;
    /// Byte offset of `JitContext::young_limit`.
    pub const YOUNG_LIMIT: usize = offset_of!(JitContext, young_limit);
    /// Byte offset of `JitContext::side_table_base`.
    pub const SIDE_TABLE_BASE: usize = offset_of!(JitContext, side_table_base);
    /// Byte offset of `JitContext::block_mask`.
    pub const BLOCK_MASK: usize = offset_of!(JitContext, block_mask);
    /// Byte offset of `JitContext::stack_limit`.
    pub const STACK_LIMIT: usize = offset_of!(JitContext, stack_limit);
    /// Byte offset of `JitContext::runtime_table`.
    pub const RUNTIME_TABLE: usize = offset_of!(JitContext, runtime_table);
    /// Byte offset of `JitContext::deopt_buf`.
    pub const DEOPT_BUF: usize = offset_of!(JitContext, deopt_buf);
    /// Byte offset of `JitContext::const_pool`.
    pub const CONST_POOL: usize = offset_of!(JitContext, const_pool);
    /// Byte offset of `JitContext::code_invalidated`.
    pub const CODE_INVALIDATED: usize = offset_of!(JitContext, code_invalidated);
    /// Byte offset of `JitContext::pending_exception`.
    pub const PENDING_EXCEPTION: usize = offset_of!(JitContext, pending_exception);
    /// Byte offset of `JitContext::interrupt_flag`.
    pub const INTERRUPT_FLAG: usize = offset_of!(JitContext, interrupt_flag);
    /// Byte offset of `JitContext::self_depth`.
    pub const SELF_DEPTH: usize = offset_of!(JitContext, self_depth);
    /// Byte offset of `JitContext::self_entry`.
    pub const SELF_ENTRY: usize = offset_of!(JitContext, self_entry);
    /// Byte offset of `JitContext::requests_flags_ptr`.
    pub const REQUESTS_FLAGS_PTR: usize = offset_of!(JitContext, requests_flags_ptr);
    /// Byte offset of `JitContext::perm_latin1_chars`.
    pub const PERM_LATIN1_CHARS: usize = offset_of!(JitContext, perm_latin1_chars);
    /// Byte offset of `JitContext::iter_second_val`.
    pub const ITER_SECOND_VAL: usize = offset_of!(JitContext, iter_second_val);
}

const _: () = {
    const WORD: usize = size_of::<usize>();
    assert!(size_of::<RawValue>() == 8);
    assert!(size_of::<Bump>() == 2 * WORD);
    assert!(jit_context_offsets::CURSOR == 0);
    assert!(jit_context_offsets::LIMIT == WORD);
    assert!(jit_context_offsets::YOUNG_LIMIT == 2 * WORD);
    assert!(jit_context_offsets::SIDE_TABLE_BASE == 3 * WORD);
    assert!(jit_context_offsets::BLOCK_MASK == 4 * WORD);
    assert!(jit_context_offsets::STACK_LIMIT == 5 * WORD);
    assert!(jit_context_offsets::RUNTIME_TABLE == 6 * WORD);
    assert!(jit_context_offsets::DEOPT_BUF == 7 * WORD);
    assert!(jit_context_offsets::CONST_POOL == 8 * WORD);
    assert!(jit_context_offsets::CODE_INVALIDATED == 9 * WORD);
    assert!(jit_context_offsets::PENDING_EXCEPTION == 10 * WORD);
    assert!(jit_context_offsets::INTERRUPT_FLAG == 10 * WORD + 1);
    #[cfg(target_pointer_width = "64")]
    assert!(jit_context_offsets::REQUESTS_FLAGS_PTR == 12 * WORD);
    #[cfg(target_pointer_width = "64")]
    assert!(jit_context_offsets::PERM_LATIN1_CHARS == 13 * WORD);
    #[cfg(target_pointer_width = "64")]
    assert!(jit_context_offsets::ITER_SECOND_VAL == 14 * WORD);

    assert!(HEAP_SHAPE_BIT == 0x4);
    assert!((FORWARDING_BIT & HEAP_SHAPE_BIT) == 0);
    assert!(OBJECT_HEADER_SIZE == 32);
    assert!(OBJECT_SHAPE_OFFSET == 0);
    assert!(OBJECT_SLOTS_OFFSET == 8);
    assert!(OBJECT_ELEMENTS_OFFSET == 16);
    assert!(OBJECT_HASH_OFFSET == 24);
    assert!(OBJECT_FLAGS_OFFSET == 28);
    assert!(INOBJECT_SLOTS_OFFSET == OBJECT_HEADER_SIZE);
    assert!(SLOT_ARRAY_CAPACITY_OFFSET == 8);
    assert!(SLOT_ARRAY_USED_OFFSET == 12);
    assert!(SLOT_ARRAY_DATA_OFFSET == 16);
    assert!(ARRAY_LENGTH_OFFSET == OBJECT_HEADER_SIZE);
    assert!(ARRAY_FLAGS_OFFSET == 36);
    assert!(
        ARRAY_BUFFER_DATA_OFFSET == OBJECT_HEADER_SIZE && ARRAY_BUFFER_BYTE_LENGTH_OFFSET == 40
    );
    assert!(ARRAY_BUFFER_MAX_BYTE_LENGTH_OFFSET == 48 && ARRAY_BUFFER_FLAGS_OFFSET == 56);
    assert!(
        TYPED_ARRAY_BUFFER_OFFSET == OBJECT_HEADER_SIZE && TYPED_ARRAY_BYTE_OFFSET_OFFSET == 40
    );
    assert!(
        TYPED_ARRAY_ARRAY_LENGTH_OFFSET == 48
            && TYPED_ARRAY_KIND_OFFSET == 56
            && TYPED_ARRAY_FLAGS_OFFSET == 57
    );
    assert!(DATA_VIEW_BUFFER_OFFSET == OBJECT_HEADER_SIZE && DATA_VIEW_BYTE_OFFSET_OFFSET == 40);
    assert!(DATA_VIEW_BYTE_LENGTH_OFFSET == 48 && DATA_VIEW_FLAGS_OFFSET == 56);
    assert!(ELEMENTS_CAPACITY_OFFSET == 8);
    assert!(ELEMENTS_FLAGS_OFFSET == 12);
    assert!(ELEMENTS_DATA_OFFSET == 16);
    assert!(SHAPE_INSTANCE_KIND_OFFSET == CELL_ALIGN);
    assert!(size_of::<InstanceType>() == 1);
    assert!(size_of::<ElementsKind>() == 1);
    assert!(size_of::<ObjectFlags>() == 4);
    assert!(size_of::<ShapeFlags>() == 4);
    assert!(size_of::<TierState>() == 1 && size_of::<FunctionKind>() == 1);
    assert!(size_of::<SfiFlags>() == 4);
    assert!(
        FUNCTION_SFI_OFFSET == OBJECT_HEADER_SIZE
            && FUNCTION_CONTEXT_OFFSET == 40
            && FUNCTION_FEEDBACK_CELL_OFFSET == 48
            && FUNCTION_ENTRY_OFFSET == 56
            && FUNCTION_INITIAL_SHAPE_OFFSET == 64
            && FUNCTION_HOME_OBJECT_OFFSET == 72
            && FUNCTION_FLAT_PREFIX_SIZE == 80
    );
    assert!(
        SFI_BYTECODE_OFFSET == 8
            && SFI_FEEDBACK_METADATA_OFFSET == 16
            && SFI_BASELINE_CODE_OFFSET == 24
            && SFI_LENGTH_OFFSET == 32
            && SFI_FORMAL_COUNT_OFFSET == 34
            && SFI_EXPECTED_PROPERTIES_OFFSET == 36
            && SFI_KIND_OFFSET == 38
            && SFI_TIER_OFFSET == 39
            && SFI_FLAGS_OFFSET == 40
            && SFI_DEOPT_COUNT_OFFSET == 44
            && SFI_OPT_ATTEMPTS_OFFSET == 46
            && SFI_SIZE == 48
    );
    assert!(
        CONTEXT_PARENT_OFFSET == 8
            && CONTEXT_LENGTH_OFFSET == 16
            && CONTEXT_FLAGS_OFFSET == 20
            && CONTEXT_SLOTS_OFFSET == 24
            && CONTEXT_FLAG_POISONED == 1
    );
    assert!(
        size_of::<FrameHeaderFlags>() == 4
            && FRAME_CALLER_FP_OFFSET == 0
            && FRAME_RETURN_PC_OFFSET == 8
            && FRAME_ARGC_OFFSET == 12
            && FRAME_FUNCTION_OFFSET == 16
            && FRAME_CONTEXT_OFFSET == 24
            && FRAME_NEW_TARGET_OFFSET == 32
            && FRAME_FEEDBACK_OFFSET == 40
            && FRAME_BYTECODE_OFFSET == 48
            && FRAME_PC_OFFSET == 56
            && FRAME_FLAGS_OFFSET == 60
            && FRAME_ARG_SLOTS_OFFSET == 64
            && FRAME_REG_COUNT_OFFSET == 68
            && FRAME_HEADER_SIZE == 72
            && FRAME_HEADER_WORDS == 9
            && FRAME_THIS_OFFSET == -8
            && FRAME_ARG0_OFFSET == -16
            && FRAME_REG0_OFFSET == 72
    );
};

/// Status code returned across the `extern "C"` JIT/runtime boundary.
#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Status {
    /// Completed normally; result is in the return register.
    Ok = 0,
    /// A JavaScript exception is stored on the context.
    Exception = 1,
    /// Execution must deoptimize to T0/T1.
    Deopt = 2,
}

/// Identifiers of `extern "C"` runtime helper entry points callable from JIT code.
#[repr(u16)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RuntimeFn {
    /// Slow-path heap allocation when bump allocation overflows the current line range.
    AllocSlow = 0,
    /// Generational write barrier slow path.
    WriteBarrier = 1,
    /// Deoptimization exit handler.
    Deoptimize = 2,
    /// Tiering budget check and interrupt poll.
    TieringCheck = 3,
    /// Generic JS call fallback.
    CallGeneric = 4,
    /// Generic JS constructor fallback.
    ConstructGeneric = 5,
    /// Generic binary `+` (including string concatenation and `ToPrimitive`).
    AddGeneric = 6,
    /// Generic `ToBoolean` conversion.
    ToBoolean = 7,
    /// Generic named property lookup fallback.
    GetNamedGeneric = 8,
    /// Generic named property store fallback.
    SetNamedGeneric = 9,
    /// Generic keyed property lookup fallback.
    GetKeyedGeneric = 10,
    /// Generic keyed property store fallback.
    SetKeyedGeneric = 11,
    /// Throw a `ReferenceError` when reading an uninitialized TDZ hole.
    ThrowTdzHole = 12,
    /// Stack overflow `RangeError`.
    ThrowStackOverflow = 13,
    /// Array `.length` assignment fast path with full spec fallback.
    SetArrayLength = 14,
    /// Multi-part string concatenation (`ConcatToString` / fused `+` chain): `(raw_slice_ptr, len)`.
    ConcatSlice = 15,
    /// Owned-accumulator string append (`s += rhs` where `lhs` is SSA-proven uniquely owned).
    StringAppendOwned = 16,
    /// Allocation-free strict equality (`===`) supporting strings and `HeapString`s.
    StrictEq = 17,
    /// Zero-argument `new Map()` allocation helper.
    NewMap = 18,
    /// Zero-argument `new Set()` allocation helper.
    NewSet = 19,
    /// Zero-copy `Map.prototype.get(key)` helper.
    MapGet = 20,
    /// Zero-copy `Map.prototype.set(key, val)` helper.
    MapSet = 21,
    /// Zero-copy `Map.prototype.has(key)` helper.
    MapHas = 22,
    /// Single-probe `Map.prototype.delete(key)` helper.
    MapDelete = 23,
    /// Zero-copy `Set.prototype.add(val)` helper.
    SetAdd = 24,
    /// Zero-copy `Set.prototype.has(val)` helper.
    SetHas = 25,
    /// Single-probe `Set.prototype.delete(val)` helper.
    SetDelete = 26,
    /// Multi-part `+` chain concatenation with JS `ToPrimitive(default)` fallback: `(raw_slice_ptr, len)`.
    AddChain = 27,
    /// Multi-part owned-accumulator append (`s += p1 + p2 + ...`): `(raw_slice_ptr, len)` with `raws[0] = s`.
    StringAppendChain = 28,
    /// Synchronous `GetIterator` helper for non-array `for-of` loops (returns negative `Int32` slot sentinel).
    GetSyncIter = 29,
    /// Synchronous `IteratorStep + IteratorValue` helper for non-array `for-of` loops (`HOLE_BITS` = done).
    IterStep = 30,
    /// Zero-GC string single-code-unit indexed lookup fallback (`HOLE_BITS` on non-Latin-1 / OOB).
    StringChar = 31,
    /// Zero-GC lexicographic string comparison returning NaN-boxed `Int32(-1 | 0 | 1)`.
    StringCmp = 32,
    /// Zero-GC `parseFloat(val)` fast path for strings/numbers (`HOLE_BITS` on other types).
    ParseFloat = 33,
    /// Zero-GC `Number(val)` fast path for primitives/strings (`HOLE_BITS` on objects/symbols/bigints).
    ToNumber = 34,
    /// Zero-copy `WeakMap.prototype.get(key)` helper (never triggers GC).
    WeakMapGet = 35,
    /// Zero-copy `WeakMap.prototype.set(key, val)` helper (never triggers GC).
    WeakMapSet = 36,
    /// Zero-copy `WeakMap.prototype.has(key)` helper (never triggers GC).
    WeakMapHas = 37,
    /// Single-probe `WeakMap.prototype.delete(key)` helper (never triggers GC).
    WeakMapDelete = 38,
    /// Safepoint-backed `Reflect.get(target, key, receiver)` fast path.
    ReflectGet = 39,
    /// Zero-GC JS `typeof` operator returning a static canonical `JsString` raw value.
    TypeOf = 40,
    /// Safepoint-backed JS `lhs in rhs` operator with zero-GC ordinary-object fast path.
    In = 41,
    /// Safepoint-backed JS `lhs instanceof rhs` operator.
    InstanceOf = 42,
    /// Safepoint-backed `RegExp.prototype.exec(str)` with zero-safepoint TLAB batch bump allocation.
    RegExpExec = 43,
    /// Safepoint-backed `RegExp.prototype.test(str)` with zero-copy R2 JIT range probe.
    RegExpTest = 44,
    /// Safepoint-backed `String.prototype.startsWith(search[, pos])` fast path.
    StringStartsWith = 45,
    /// Safepoint-backed `String.prototype.endsWith(search[, pos])` fast path.
    StringEndsWith = 46,
    /// Safepoint-backed `String.prototype.slice(start[, end])` fast path with TLAB allocation.
    StringSlice = 47,
    /// Safepoint-backed `String.prototype.indexOf(search[, pos])` fast path.
    StringIndexOf = 48,
    /// Safepoint-backed `String.prototype.includes(search[, pos])` fast path.
    StringIncludes = 49,
    /// Safepoint-backed `Object.prototype.hasOwnProperty` / `Object.hasOwn` fast path.
    HasOwnProperty = 50,
    /// Safepoint-backed `CreateForInIterator` returning either a cached `ElementsCell` (`idx >= 0`)
    /// or a negative `Int32` generic iterator-stack handle.
    CreateForInIter = 51,
    /// Zero-GC helper returning the active T2 invocation's actual argument count (`Int32`).
    GetActualArgc = 52,
    /// Zero-GC helper returning the active T2 invocation's `idx`-th argument (`HOLE_BITS` on bailout).
    GetActualArg = 53,
}

impl RuntimeFn {
    /// Total number of runtime helper entries in the dispatch table.
    pub const COUNT: usize = 54;

    /// Returns the zero-based table slot index for this helper.
    #[must_use]
    pub const fn index(self) -> usize {
        self as usize
    }

    /// Returns the byte offset inside the `[*const u8; COUNT]` runtime table.
    #[must_use]
    pub const fn table_byte_offset(self) -> usize {
        self.index() * size_of::<usize>()
    }
}

/// Pure-data layout table passed to compiler backends (`boa_mir`, `boa_masm`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TargetLayout {
    /// Pointer width in bytes (8 on 64-bit targets).
    pub pointer_bytes: u8,
    /// Size in bytes of every cell's leading header word.
    pub cell_header_bytes: u8,
    /// Byte offset of `JitContext::bump.cursor`.
    pub jcx_bump_cursor: u16,
    /// Byte offset of `JitContext::bump.limit`.
    pub jcx_bump_limit: u16,
    /// Byte offset of `JitContext::runtime_table`.
    pub jcx_runtime_table: u16,
    /// Byte offset of `JitContext::deopt_buf`.
    pub jcx_deopt_buf: u16,
    /// Byte offset of `JitContext::const_pool`.
    pub jcx_const_pool: u16,
    /// Byte offset of `JitContext::code_invalidated`.
    pub jcx_code_invalidated: u16,
    /// Byte offset of `JitContext::pending_exception`.
    pub jcx_pending_exception: u16,
    /// Byte offset of `JitContext::interrupt_flag`.
    pub jcx_interrupt_flag: u16,
}

impl TargetLayout {
    /// Layout constants for the current compilation target.
    #[allow(clippy::cast_possible_truncation)]
    pub const HOST: Self = Self {
        pointer_bytes: size_of::<usize>() as u8,
        cell_header_bytes: size_of::<usize>() as u8,
        jcx_bump_cursor: jit_context_offsets::CURSOR as u16,
        jcx_bump_limit: jit_context_offsets::LIMIT as u16,
        jcx_runtime_table: jit_context_offsets::RUNTIME_TABLE as u16,
        jcx_deopt_buf: jit_context_offsets::DEOPT_BUF as u16,
        jcx_const_pool: jit_context_offsets::CONST_POOL as u16,
        jcx_code_invalidated: jit_context_offsets::CODE_INVALIDATED as u16,
        jcx_pending_exception: jit_context_offsets::PENDING_EXCEPTION as u16,
        jcx_interrupt_flag: jit_context_offsets::INTERRUPT_FLAG as u16,
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn raw_value_round_trips_scalars_and_tags() {
        assert_eq!(RawValue::NULL.tag(), ValueTag::Null);
        assert_eq!(RawValue::UNDEFINED.tag(), ValueTag::Undefined);
        assert_eq!(RawValue::HOLE.tag(), ValueTag::Hole);
        assert!(RawValue::HOLE.is_hole());
        assert!(!RawValue::UNDEFINED.is_hole());
        assert_eq!(RawValue::from_bool(false).as_bool(), Some(false));
        assert_eq!(RawValue::from_bool(true).as_bool(), Some(true));

        for v in [i32::MIN, -1, 0, 1, 42, i32::MAX] {
            let raw = RawValue::from_i32(v);
            assert_eq!(raw.tag(), ValueTag::Int32);
            assert_eq!(raw.as_i32(), Some(v));
            assert!(!raw.is_pointer());
        }

        for f in [0.0, -0.0, 1.5, -1e100, f64::INFINITY, f64::NEG_INFINITY] {
            let raw = RawValue::from_f64(f);
            assert_eq!(raw.tag(), ValueTag::Float64);
            assert_eq!(raw.as_f64().map(f64::to_bits), Some(f.to_bits()));
        }

        let crafted_nan = f64::from_bits(OBJECT_TAG | 0x1234_5678);
        assert!(crafted_nan.is_nan());
        let boxed_nan = RawValue::from_f64(crafted_nan);
        assert_eq!(boxed_nan.to_bits(), CANONICAL_NAN);
        assert_eq!(boxed_nan.tag(), ValueTag::Float64);
        assert!(!boxed_nan.is_pointer());
    }

    #[test]
    fn raw_value_validates_pointer_alignment_and_width() {
        assert!(RawValue::from_object_addr(0).is_none());
        assert!(RawValue::from_object_addr(0x1004).is_none());
        assert!(RawValue::from_object_addr(1usize << 48).is_none());

        let addr = 0x0000_1234_5678_9AB0usize;
        let obj = RawValue::from_object_addr(addr).expect("valid aligned 48-bit address");
        assert_eq!(obj.tag(), ValueTag::Object);
        assert!(obj.is_object());
        assert!(obj.is_pointer());
        assert_eq!(obj.as_pointer_addr(), Some(addr));

        let sym = RawValue::from_symbol_addr(addr).expect("valid symbol address");
        assert_eq!(sym.tag(), ValueTag::Symbol);
        assert!(!sym.is_object());
        assert!(sym.is_pointer());
        assert_eq!(sym.as_pointer_addr(), Some(addr));
    }

    #[test]
    fn raw_value_symbol_addr_allows_low_tag_bits_while_others_require_align() {
        assert!(RawValue::from_symbol_addr(0).is_none());
        assert!(RawValue::from_symbol_addr(1usize << 48).is_none());
        assert!(RawValue::from_symbol_addr((1usize << 48) | 1).is_none());

        let tagged_addrs = [
            0x1usize,
            0x3usize,
            0x5usize,
            0x7usize,
            0x0000_1234_5678_9AB1usize,
            0x0000_1234_5678_9AB3usize,
            0x0000_1234_5678_9AB5usize,
            0x0000_1234_5678_9AB7usize,
            0x0000_FFFF_FFFF_FFFFusize,
        ];
        for addr in tagged_addrs {
            let sym = RawValue::from_symbol_addr(addr).expect("valid 48-bit tagged symbol addr");
            assert_eq!(sym.tag(), ValueTag::Symbol);
            assert!(sym.is_pointer());
            assert!(!sym.is_object());
            assert_eq!(sym.as_pointer_addr(), Some(addr));

            assert!(RawValue::from_object_addr(addr).is_none());
            assert!(RawValue::from_string_addr(addr).is_none());
            assert!(RawValue::from_bigint_addr(addr).is_none());
        }
    }

    #[test]
    fn host_target_layout_matches_offsets() {
        assert_eq!(
            usize::from(TargetLayout::HOST.jcx_bump_cursor),
            jit_context_offsets::CURSOR
        );
        assert_eq!(
            usize::from(TargetLayout::HOST.jcx_bump_limit),
            jit_context_offsets::LIMIT
        );
        assert_eq!(
            usize::from(TargetLayout::HOST.jcx_pending_exception),
            jit_context_offsets::PENDING_EXCEPTION
        );
        assert_eq!(
            usize::from(TargetLayout::HOST.jcx_interrupt_flag),
            jit_context_offsets::INTERRUPT_FLAG
        );
    }

    #[test]
    fn object_abi_flags_and_elements_kind_invariants() {
        assert!(ElementsKind::PackedInt32.is_packed());
        assert!(!ElementsKind::HoleyInt32.is_packed());
        assert!(ElementsKind::HoleyAny.is_holey());
        assert!(ElementsKind::TypedInt8.is_typed());
        assert!(ElementsKind::TypedBigUint64.is_typed());
        assert!(!ElementsKind::Dictionary.is_typed());

        let mut of = ObjectFlags::EMPTY;
        assert!(of.is_empty());
        of |= ObjectFlags::NOT_EXTENSIBLE | ObjectFlags::WATCHED;
        assert!(of.contains(ObjectFlags::NOT_EXTENSIBLE));
        assert!(of.contains(ObjectFlags::WATCHED));
        assert!(!of.contains(ObjectFlags::FROZEN));
        assert_eq!(
            of.difference(ObjectFlags::WATCHED),
            ObjectFlags::NOT_EXTENSIBLE
        );

        let sf = ShapeFlags::STABLE.union(ShapeFlags::PROTOTYPE_SHAPE);
        assert!(sf.contains(ShapeFlags::STABLE));
        assert_eq!(ShapeFlags::from_bits_truncate(u32::MAX), ShapeFlags::ALL);

        assert_eq!(TierState::default(), TierState::Interpreted);
        assert_eq!(TierState::OptimizedFailed as u8, 4);
        assert_eq!(FunctionKind::default(), FunctionKind::Normal);
        assert_eq!(FunctionKind::AsyncGenerator as u8, 7);
        let sfi_flags = SfiFlags::STRICT | SfiFlags::HAS_PROTOTYPE_PROPERTY | SfiFlags::IS_LAZY;
        assert!(sfi_flags.contains(SfiFlags::HAS_PROTOTYPE_PROPERTY));
        assert!(
            !sfi_flags
                .difference(SfiFlags::IS_LAZY)
                .contains(SfiFlags::IS_LAZY)
        );
        let frame_flags = FrameHeaderFlags::CONSTRUCT | FrameHeaderFlags::ENTRY;
        assert!(frame_flags.contains(FrameHeaderFlags::CONSTRUCT));
        assert!(frame_flags.contains(FrameHeaderFlags::ENTRY));
        assert!(!frame_flags.contains(FrameHeaderFlags::BASELINE));
    }
}
