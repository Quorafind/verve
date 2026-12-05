//! Compile-time and in-heap [`FeedbackMetadata`] describing the feedback slot layout of a function.

#![cfg_attr(not(test), forbid(clippy::unwrap_used))]

use core::mem::{align_of, offset_of, size_of};
use core::slice;

use boa_heap::{
    CELL_ALIGN, CellHeader, CellKind, CellPtr, CellRef, CellShape, Heap, SizeRule, Visitor,
    cell_prefix_ref, untyped_cell_type_id,
};
use boa_jit_abi::FeedbackSlotKind;

const METADATA_LEN_OFFSET: usize = 8;
const METADATA_KINDS_OFFSET: usize = 16;

/// Fixed 16-byte header prefix of an in-heap `FeedbackMetadataCell`.
#[repr(C)]
struct FeedbackMetadataHeader {
    header: CellHeader,
    len: u32,
    _pad: u32,
}

const _: () = {
    assert!(size_of::<FeedbackMetadataHeader>() == METADATA_KINDS_OFFSET);
    assert!(align_of::<FeedbackMetadataHeader>() == CELL_ALIGN);
    assert!(offset_of!(FeedbackMetadataHeader, len) == METADATA_LEN_OFFSET);
};

fn metadata_cell_size(cell: CellRef<'_>) -> usize {
    // SAFETY: `len` (`u32`) is initialized at 4-byte-aligned offset `8`.
    #[allow(clippy::cast_ptr_alignment)]
    let len = unsafe {
        cell.as_ptr()
            .cast::<u32>()
            .add(METADATA_LEN_OFFSET / size_of::<u32>())
            .read()
    } as usize;
    let raw = METADATA_KINDS_OFFSET + len;
    raw.next_multiple_of(CELL_ALIGN)
}

fn trace_metadata_cell(_cell: CellRef<'_>, _visitor: &mut Visitor) {}

static FEEDBACK_METADATA_KIND: CellKind = CellKind {
    name: "FeedbackMetadataCell",
    size: SizeRule::Dynamic(metadata_cell_size),
    trace: trace_metadata_cell,
    finalize: None,
    type_id: untyped_cell_type_id,
};

static FEEDBACK_METADATA_SHAPE: CellShape = CellShape {
    kind: &FEEDBACK_METADATA_KIND,
};

/// Immutable slot-kind table attached to a [`CodeBlock`](crate::vm::CodeBlock).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct FeedbackMetadata {
    slots: Box<[FeedbackSlotKind]>,
}

impl FeedbackMetadata {
    /// Creates metadata from a boxed slice of slot kinds.
    #[must_use]
    pub(crate) fn from_slots(slots: Box<[FeedbackSlotKind]>) -> Self {
        Self { slots }
    }

    /// Number of feedback slots registered for this function.
    #[inline]
    #[must_use]
    pub(crate) fn len(&self) -> usize {
        self.slots.len()
    }

    /// Returns `true` when no feedback slots were registered.
    #[inline]
    #[must_use]
    #[allow(dead_code)]
    pub(crate) fn is_empty(&self) -> bool {
        self.slots.is_empty()
    }

    /// Returns the slice of all slot kinds.
    #[inline]
    #[must_use]
    pub(crate) fn slots(&self) -> &[FeedbackSlotKind] {
        &self.slots
    }

    /// Returns the kind of slot `index`, or `None` if out of bounds.
    #[inline]
    #[must_use]
    pub(crate) fn kind(&self, index: u32) -> Option<FeedbackSlotKind> {
        self.slots.get(index as usize).copied()
    }

    /// Materializes this metadata table as an immutable finalizer-free in-heap cell for SFI.
    #[must_use]
    pub(crate) fn alloc_cell_in(&self, heap: &mut Heap) -> CellPtr {
        let len = u32::try_from(self.slots.len()).expect("feedback metadata slot count fits u32");
        let byte_size = METADATA_KINDS_OFFSET
            .checked_add(self.slots.len())
            .and_then(|n| n.checked_next_multiple_of(CELL_ALIGN))
            .expect("FeedbackMetadataCell byte size overflow");
        let slots = &self.slots;
        heap.alloc_dynamic_raw(&FEEDBACK_METADATA_SHAPE, byte_size, |base| {
            // SAFETY: `byte_size` is 8-byte aligned and covers header + `len` bytes.
            #[allow(clippy::cast_ptr_alignment)]
            unsafe {
                base.add(METADATA_LEN_OFFSET).cast::<u32>().write(len);
                base.add(METADATA_LEN_OFFSET + 4).cast::<u32>().write(0);
                let dst = base.add(METADATA_KINDS_OFFSET);
                for (i, kind) in slots.iter().enumerate() {
                    dst.add(i).write(*kind as u8);
                }
            }
        })
    }

    /// Reads the slot count of a materialized `FeedbackMetadataCell`.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn cell_slot_count(cell: CellPtr) -> usize {
        // SAFETY: Caller passes a live `FeedbackMetadataCell`.
        let hdr = unsafe { cell_prefix_ref::<FeedbackMetadataHeader>(cell) };
        hdr.len as usize
    }

    /// Reads the raw slot-kind bytes of a materialized `FeedbackMetadataCell`.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn cell_slot_kind(cell: CellPtr, index: usize) -> Option<FeedbackSlotKind> {
        // SAFETY: Caller passes a live `FeedbackMetadataCell`.
        let hdr = unsafe { cell_prefix_ref::<FeedbackMetadataHeader>(cell) };
        let len = hdr.len as usize;
        if index >= len {
            return None;
        }
        // SAFETY: `index < len` lies inside the initialized trailing byte slice.
        let raw = unsafe {
            let bytes = slice::from_raw_parts(cell.as_ptr().add(METADATA_KINDS_OFFSET), len);
            bytes[index]
        };
        FeedbackSlotKind::from_u8(raw)
    }
}

/// Incremental builder used by [`ByteCompiler`](crate::bytecompiler::ByteCompiler) to allocate
/// monotonic feedback slot indices.
#[derive(Debug, Default)]
pub(crate) struct FeedbackMetadataBuilder {
    slots: Vec<FeedbackSlotKind>,
}

impl FeedbackMetadataBuilder {
    /// Registers a new feedback slot of `kind` and returns its 0-based index.
    #[inline]
    pub(crate) fn alloc_slot(&mut self, kind: FeedbackSlotKind) -> u32 {
        let index = u32::try_from(self.slots.len()).expect("feedback slot count fits u32");
        self.slots.push(kind);
        index
    }

    /// Finishes building and returns the immutable [`FeedbackMetadata`].
    #[must_use]
    pub(crate) fn build(self) -> FeedbackMetadata {
        FeedbackMetadata {
            slots: self.slots.into_boxed_slice(),
        }
    }
}

// Keep imports used in both test and non-test builds without dead warnings.
#[cfg(not(test))]
const _: fn(CellPtr) -> &'static FeedbackMetadataHeader = |c| {
    // SAFETY: Type-level reference check only; never called.
    unsafe { cell_prefix_ref::<FeedbackMetadataHeader>(c) }
};
#[cfg(not(test))]
const _: fn(*const u8, usize) -> &'static [u8] = |p, n| {
    // SAFETY: Type-level reference check only; never called.
    unsafe { slice::from_raw_parts(p, n) }
};
