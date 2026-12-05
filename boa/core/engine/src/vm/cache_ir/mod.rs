//! Linear `CacheIR` stub representation, verifier, T0 interpreter, attachers, and megamorphic
//! cache (J5-2 / J5-3).

#![cfg_attr(not(test), forbid(clippy::unwrap_used))]

pub(crate) mod attach;
pub(crate) mod interp;
pub(crate) mod megamorphic;
pub(crate) mod ops;
pub(crate) mod stub;

#[allow(unused_imports)]
pub(crate) use attach::{
    attach_add_named, attach_get_keyed, attach_get_length, attach_get_named, attach_set_keyed,
    attach_set_named, has_ordinary_property_methods, try_megamorphic_get, try_megamorphic_set,
};
#[allow(unused_imports)]
pub(crate) use interp::{StubOutcome, run_ic_chain_get, run_ic_chain_set, run_stub_linear};
#[allow(unused_imports)]
pub(crate) use megamorphic::{MegamorphicCache, MegamorphicHit, MegamorphicKind};
#[allow(unused_imports)]
pub(crate) use ops::{
    CacheIrDecoder, CacheIrInstr, CacheIrWriter, CacheOp, FieldIdx, Int32Id, MAX_STUB_OPERANDS,
    ObjId, StrId, ValueId, hash_stub_ops, verify_cache_ir,
};
#[allow(unused_imports)]
pub(crate) use stub::{
    CacheIrStub, FastStub, IcKind, MAX_IC_STUBS, STUB_FIELD_SCALAR_OFFSET, STUB_FIELD_STRIDE,
    STUB_FIELD_WEAK_OFFSET, STUB_FIELDS_PTR_OFFSET, STUB_JIT_ENTRY_OFFSET, STUB_NEXT_OFFSET,
    StubFieldEntry, StubFieldKind, attach_stub_to_slot, prune_stale_stubs,
};
