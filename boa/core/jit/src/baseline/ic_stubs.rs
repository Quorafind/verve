//! Architecture-neutral `CacheIR` native stub cache and codegen driver (JIT v2 J6-3/J6-6).
//!
//! Each distinct `(IcKind, ops)` bytecode pattern is compiled at most once per `BaselineEngine`
//! and shared across every IC site in the context. Site-specific weak cells (`Shape`, `Holder`,
//! `ValidityCell`) and slot indices are loaded out-of-line from `CacheIrStub::fields_ptr` at
//! runtime so moving GC updates weak pointers in place without patching executable pages.

#![cfg_attr(not(test), forbid(clippy::unwrap_used))]

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
use std::rc::Rc;

use boa_masm::Label;
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
use boa_masm::exec::{ExecRegion, LiveCode};
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
use rustc_hash::FxHashMap;

use boa_core::vm::cache_ir::{
    CacheIrDecoder, CacheIrInstr, CacheIrStub, FastStub, STUB_FIELD_SCALAR_OFFSET,
    STUB_FIELD_STRIDE, STUB_FIELD_WEAK_OFFSET,
};

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
use super::backend::ActiveIcStubBackend;

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
const MAX_CACHED_STUBS: usize = 128;

/// Computes the byte displacement of field `field_idx` plus `extra` inside `CacheIrStub::fields`.
#[inline]
pub(crate) fn field_disp(field_idx: u16, extra: usize) -> Option<i32> {
    let off = usize::from(field_idx)
        .checked_mul(STUB_FIELD_STRIDE)?
        .checked_add(extra)?;
    i32::try_from(off).ok()
}

/// Architecture-specific native code emitter for leaf fast stubs and generic `CacheIR` stubs.
pub(crate) trait IcStubBackend: Sized {
    fn emit_leaf_own_load(shape_disp: i32, slot_disp: i32, in_object: bool) -> Option<Vec<u8>>;
    fn emit_leaf_proto_load(
        shape_disp: i32,
        validity_disp: i32,
        holder_disp: i32,
        slot_disp: i32,
        in_object: bool,
    ) -> Option<Vec<u8>>;
    fn emit_leaf_array_length() -> Option<Vec<u8>>;
    fn emit_leaf_string_length() -> Option<Vec<u8>>;
    fn emit_leaf_string_char(char_table_ptr: usize) -> Option<Vec<u8>>;
    fn emit_leaf_dense_load() -> Option<Vec<u8>>;

    fn new_generic(inputs: u16) -> (Self, Label);
    fn emit_generic_instr(&mut self, instr: CacheIrInstr, miss: Label) -> bool;
    fn finish_generic(self, miss: Label) -> Option<Vec<u8>>;
}

/// Per-`BaselineEngine` cache of compiled shared `CacheIR` native stubs keyed by `(IcKind, ops)`.
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
#[derive(Debug)]
pub(crate) struct IcStubCache {
    live: Rc<LiveCode>,
    entries: FxHashMap<(u8, Box<[u8]>), ExecRegion>,
}

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
impl IcStubCache {
    #[must_use]
    pub(crate) fn new() -> Self {
        Self {
            live: Rc::new(LiveCode::unlimited()),
            entries: FxHashMap::default(),
        }
    }

    /// Returns a shared compiled native entry pointer for `stub`, or `0` if unsupported.
    pub(crate) fn get_or_compile(&mut self, stub: &CacheIrStub, char_table_ptr: usize) -> usize {
        let key = (stub.kind as u8, stub.ops.clone());
        if let Some(region) = self.entries.get(&key) {
            return region.as_ptr() as usize;
        }
        if self.entries.len() >= MAX_CACHED_STUBS {
            return 0;
        }
        let Some(bytes) = compile_stub_bytes::<ActiveIcStubBackend>(stub, char_table_ptr) else {
            return 0;
        };
        let Ok(region) = ExecRegion::new(&bytes, &self.live, None) else {
            return 0;
        };
        let entry = region.as_ptr() as usize;
        self.entries.insert(key, region);
        entry
    }

    /// Drops all compiled shared IC stub executable mappings so idle contexts release RX pages.
    pub(crate) fn clear(&mut self) {
        self.entries.clear();
        self.entries.shrink_to_fit();
    }
}

/// Compiles a `CacheIrStub` into raw native machine code bytes for backend `B`.
pub(crate) fn compile_stub_bytes<B: IcStubBackend>(
    stub: &CacheIrStub,
    char_table_ptr: usize,
) -> Option<Vec<u8>> {
    if let Some(fast_bytes) = try_compile_leaf_fast_stub::<B>(stub, char_table_ptr) {
        return Some(fast_bytes);
    }
    compile_generic_stub::<B>(stub)
}

/// Emits zero-stack-frame pure-register leaf stubs for the hottest read-only `CacheIR` patterns.
fn try_compile_leaf_fast_stub<B: IcStubBackend>(
    stub: &CacheIrStub,
    char_table_ptr: usize,
) -> Option<Vec<u8>> {
    let mut dec = CacheIrDecoder::new(&stub.ops);
    let mut instrs = [CacheIrInstr::ReturnUndefined {}; 8];
    let mut len = 0usize;
    while let Ok(Some(ins)) = dec.next_instr() {
        if len >= instrs.len() {
            return None;
        }
        instrs[len] = ins;
        len += 1;
    }

    match stub.fast {
        FastStub::OwnFixedLoad { shape_field, .. } => {
            if let CacheIrInstr::LoadFixedSlot { slot_field, .. } = instrs[2] {
                let shape_disp = field_disp(shape_field, STUB_FIELD_WEAK_OFFSET)?;
                let slot_disp = field_disp(slot_field, STUB_FIELD_SCALAR_OFFSET)?;
                return B::emit_leaf_own_load(shape_disp, slot_disp, true);
            }
        }
        FastStub::OwnDynamicLoad { shape_field, .. } => {
            if let CacheIrInstr::LoadDynamicSlot { slot_field, .. } = instrs[2] {
                let shape_disp = field_disp(shape_field, STUB_FIELD_WEAK_OFFSET)?;
                let slot_disp = field_disp(slot_field, STUB_FIELD_SCALAR_OFFSET)?;
                return B::emit_leaf_own_load(shape_disp, slot_disp, false);
            }
        }
        FastStub::ProtoLoad {
            shape_field,
            validity_field,
            holder_field,
            in_object,
            ..
        } => {
            let (CacheIrInstr::LoadProtoFixedSlot { slot_field, .. }
            | CacheIrInstr::LoadProtoDynamicSlot { slot_field, .. }) = instrs[3]
            else {
                return None;
            };
            let shape_disp = field_disp(shape_field, STUB_FIELD_WEAK_OFFSET)?;
            let validity_disp = field_disp(validity_field, STUB_FIELD_WEAK_OFFSET)?;
            let holder_disp = field_disp(holder_field, STUB_FIELD_WEAK_OFFSET)?;
            let slot_disp = field_disp(slot_field, STUB_FIELD_SCALAR_OFFSET)?;
            return B::emit_leaf_proto_load(
                shape_disp,
                validity_disp,
                holder_disp,
                slot_disp,
                in_object,
            );
        }
        FastStub::ArrayLength => return B::emit_leaf_array_length(),
        FastStub::StringLength => return B::emit_leaf_string_length(),
        FastStub::StringChar => {
            if char_table_ptr == 0 {
                return None;
            }
            return B::emit_leaf_string_char(char_table_ptr);
        }
        FastStub::DenseElementLoad => return B::emit_leaf_dense_load(),
        _ => {}
    }
    None
}

fn compile_generic_stub<B: IcStubBackend>(stub: &CacheIrStub) -> Option<Vec<u8>> {
    let (mut backend, miss) = B::new_generic(stub.kind.input_count());
    let mut dec = CacheIrDecoder::new(&stub.ops);
    while let Some(instr) = dec.next_instr().ok()? {
        if !backend.emit_generic_instr(instr, miss) {
            return None;
        }
    }
    backend.finish_generic(miss)
}
