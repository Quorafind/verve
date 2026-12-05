//! Linear `CacheIR` stub representation, verifier, T0 interpreter, and megamorphic cache (J5-2).

#![cfg_attr(not(test), forbid(clippy::unwrap_used))]
#![cfg_attr(not(test), allow(dead_code))]

pub(crate) mod megamorphic;
pub(crate) mod ops;
pub(crate) mod stub;

#[allow(unused_imports)]
pub(crate) use megamorphic::{MegamorphicCache, MegamorphicHit, MegamorphicKind};
#[allow(unused_imports)]
pub(crate) use ops::{
    CacheIrDecoder, CacheIrInstr, CacheIrWriter, CacheOp, FieldIdx, Int32Id, ObjId, StrId, ValueId,
    hash_stub_ops, verify_cache_ir,
};
#[allow(unused_imports)]
pub(crate) use stub::{
    CacheIrStub, FastStub, IcKind, MAX_IC_STUBS, StubFieldEntry, StubFieldKind,
    attach_stub_to_slot, prune_stale_stubs,
};
