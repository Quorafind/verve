//! SSA mid-level IR, graph builder, dominator verifier, and text printer for Boa JIT v2 (T2).

#![forbid(unsafe_code)]
#![cfg_attr(not(test), forbid(clippy::unwrap_used))]
pub mod builder;
pub mod effects;
pub mod index;
pub mod ir;
pub mod lower;
pub mod pass;
pub mod print;
pub mod snapshot;
#[cfg(test)]
mod tests;
pub mod verify;
pub use builder::FuncBuilder;
pub use effects::{AliasKinds, AliasSet, Effects};
pub use index::{
    AllocId, AtomId, BlockId, BuiltinId, FsId, FunctionRef, HeapRef, Idx, IndexVec, InstId,
    ProtectorId, Reg, ValueId,
};
pub use ir::{
    BitOp, Block, CallTarget, ConstVal, Def, DeoptReason, FieldKind, FloatCmp, FrameState, FsValue,
    Func, Inst, IntCmp, IntrinsicOp, JsTypeTag, ObjKindTest, OnOverflow, Op, OpSignature,
    OperandRepr, Repr, Terminator, TypeSet, TypedArrayKind, ValueData, VirtualObject,
};
pub use pass::{
    IntRange, PassStats, PipelineStats, const_fold, dce, escape_and_forward, gvn, licm,
    propagate_types_and_simplify_boxes, range_analysis, replace_uses, run_default_pipeline,
    run_default_pipeline_checked,
};
pub use print::format_func;
pub use snapshot::{
    CompareBits, CompiledFunction, ConstSnap, Dependency, DependencyEpochs, FunctionSnap,
    HandlerSnap, IcSnap, IcState, PropertyDetailsSnap, SfiFlags, ShapeSnap, SlotSnap, Snapshot,
    StubField, StubSnap, TypeBits,
};
pub use verify::{DomTree, VerifyError, verify};
