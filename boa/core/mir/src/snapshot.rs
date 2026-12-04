//! Pure-data `Send` boundary types exchanged between the main JS thread and the T2 compiler thread.

use crate::index::{AtomId, FsId, FunctionRef, HeapRef, ProtectorId, Reg};
use crate::ir::{DeoptReason, Func, TypeSet};
use bitflags::bitflags;
use boa_jit_abi::{RawValue, TargetLayout};
macro_rules! snap_flags {
    ($($name:ident: $ty:ty => $edoc:literal { $($c:ident = $v:expr, $doc:literal;)* })*) => {
        $(bitflags! { #[doc = $edoc] #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)] pub struct $name: $ty { $(#[doc = $doc] const $c = $v;)* } })*
    };
}
macro_rules! snap_enums {
    ($($der:meta $name:ident => $edoc:literal { $($v:ident $(($($t:ty),*))? => $doc:literal),* $(,)? })*) => {
        $(#[doc = $edoc] #[$der] pub enum $name { $(#[doc = $doc] $v $(($($t),*))?,)* })*
    };
}
snap_flags! {
    SfiFlags: u16 => "Pure-data flags copied from a function's shared function info." { STRICT = 1 << 0, "Strict."; CONSTRUCTOR = 1 << 1, "Constructor."; ARROW = 1 << 2, "Arrow."; DERIVED_CONSTRUCTOR = 1 << 3, "Derived."; HAS_ARGUMENTS = 1 << 4, "Uses `arguments`."; }
    TypeBits: u8 => "Monotonic operand type feedback collected at binary arithmetic sites." { INT32 = 1 << 0, "`Int32`."; DOUBLE = 1 << 1, "`Float64`."; STRING = 1 << 2, "String."; BIGINT = 1 << 3, "`BigInt`."; OTHER = 1 << 4, "Other."; INT32_OVERFLOWED = 1 << 5, "`Int32` overflow."; }
    CompareBits: u8 => "Monotonic operand type feedback collected at comparison sites." { INT32 = 1 << 0, "`Int32`."; NUMBER = 1 << 1, "Number."; STRING = 1 << 2, "String/atom."; SYMBOL = 1 << 3, "Symbol."; RECEIVER = 1 << 4, "Object."; NULLISH = 1 << 5, "Nullish."; OTHER = 1 << 6, "Other."; }
}
snap_enums! {
    derive(Debug, Clone, Copy, PartialEq, Eq, Hash) ConstSnap => "Constant entry stored in [`Snapshot::constants`]." { Raw(RawValue) => "Encoded scalar.", Heap(HeapRef, TypeSet) => "Known heap ref.", Atom(AtomId) => "Interned atom." }
    derive(Debug, Clone, Copy, PartialEq, Eq, Hash) IcState => "Polymorphism state of an inline cache site." { Uninitialized => "No stub.", Monomorphic => "Single stub.", Polymorphic => "2-4 stubs.", Megamorphic => "Megamorphic fallback." }
    derive(Debug, Clone, Copy, PartialEq, Eq, Hash) StubField => "Resolved data field referenced by a `CacheIR` stub bytecode stream." { Shape(HeapRef) => "Shape ref.", Offset(u32) => "Slot offset.", Function(HeapRef) => "Function ref.", Atom(AtomId) => "Atom key.", Cell(HeapRef) => "Validity/global cell.", Int(i32) => "Integer immediate." }
    derive(Debug, Clone, PartialEq, Eq) SlotSnap => "Snapshot of a single entry in a function's feedback vector." { BinaryOp(TypeBits) => "Binary arithmetic.", Compare(CompareBits) => "Comparison.", Call(Option<HeapRef>, Option<FunctionRef>, u32, bool) => "Call feedback.", Ic(IcSnap) => "Inline cache.", Literal(Option<HeapRef>, bool) => "Literal site.", Other => "Auxiliary slot." }
    derive(Debug, Clone, Copy, PartialEq, Eq, Hash) Dependency => "Speculative runtime invariant assumed by compiled T2 machine code." { Validity(HeapRef) => "`ValidityCell` valid.", Protector(ProtectorId) => "Protector intact.", StableShape(HeapRef) => "Shape stable.", FieldRepr(HeapRef, u32) => "Field repr unchanged.", FieldConst(HeapRef, u32) => "Field still const.", InitialShape(HeapRef) => "Initial shape unchanged." }
}
/// Exception handler range `(start, end, handler, exception_reg)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct HandlerSnap(pub u32, pub u32, pub u32, pub Reg);
/// Named property descriptor `(in_object, slot, is_const, narrowed_type)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct PropertyDetailsSnap(pub bool, pub u32, pub bool, pub TypeSet);
/// Immutable compilation input snapshot captured on the main JS thread.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Snapshot {
    /// Root function being compiled.
    pub root: FunctionSnap,
    /// Inlining candidates reachable from monomorphic call feedback.
    pub functions: Vec<FunctionSnap>,
    /// Shapes referenced by feedback, literals, and `CacheIR` stubs.
    pub shapes: Vec<ShapeSnap>,
    /// Compile-time constant table.
    pub constants: Vec<ConstSnap>,
    /// Total number of [`HeapRef`] slots reserved on the main thread for this job.
    pub heap_refs: u32,
    /// Dependency states observed at snapshot time, re-validated before install.
    pub epochs: DependencyEpochs,
    /// Target ABI layout constants from `boa_jit_abi`.
    pub layout: &'static TargetLayout,
}
/// Pure-data snapshot of a single JavaScript function and its feedback vector.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FunctionSnap {
    /// Root reference to the shared function info.
    pub sfi: HeapRef,
    /// Raw v2 bytecode bytes.
    pub bytecode: Box<[u8]>,
    /// Exception handler table for lazy deopt on caught exceptions.
    pub handlers: Box<[HandlerSnap]>,
    /// Feedback slots aligned with the function's feedback metadata.
    pub feedback: Box<[SlotSnap]>,
    /// Number of bytecode virtual registers.
    pub register_count: u16,
    /// Formal parameter count.
    pub formal_count: u16,
    /// Function attributes copied from SFI.
    pub flags: SfiFlags,
}
/// Pure-data snapshot of a hidden shape.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShapeSnap {
    /// Stable shape identifier across moving GC cycles.
    pub id: u32,
    /// Root reference to the `Shape` cell.
    pub heap_ref: HeapRef,
    /// Raw instance type tag (`u8`).
    pub instance_type: u8,
    /// Word offset of the first in-object slot.
    pub inobject_start: u16,
    /// Owned property descriptors `(key, details)`.
    pub properties: Box<[(AtomId, PropertyDetailsSnap)]>,
    /// Optional prototype object reference.
    pub prototype: Option<HeapRef>,
    /// Whether no transition out of this shape existed at snapshot time.
    pub stable: bool,
}
/// Snapshot of a single `CacheIR` stub inside an [`IcSnap`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StubSnap {
    /// Linear `CacheIR` opcode byte stream.
    pub ops: Box<[u8]>,
    /// Out-of-line constant fields indexed by the `CacheIR` stream.
    pub fields: Box<[StubField]>,
}
/// Snapshot of an inline cache feedback slot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IcSnap {
    /// Current IC polymorphism state.
    pub state: IcState,
    /// Ordered stub chain.
    pub stubs: Box<[StubSnap]>,
}
/// Dependency states recorded when taking a [`Snapshot`], re-checked before code installation.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DependencyEpochs {
    /// `(validity_cell, was_valid)` entries.
    pub validity_cells: Vec<(HeapRef, bool)>,
    /// `(protector, was_intact)` entries.
    pub protectors: Vec<(ProtectorId, bool)>,
    /// `(shape, was_stable)` entries.
    pub stable_shapes: Vec<(HeapRef, bool)>,
}
/// Pure-data T2 compilation output sent from the compiler thread back to the main JS thread.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompiledFunction {
    /// Emitted native machine code bytes.
    pub code: Vec<u8>,
    /// Deoptimization exit table `(code_offset, fs, reason)`.
    pub deopt_table: Vec<(u32, FsId, DeoptReason)>,
    /// GC stack-map and lazy-deopt safepoint table `(code_offset, stack_offsets, lazy_fs)`.
    pub safepoints: Vec<(u32, Box<[u32]>, Option<FsId>)>,
    /// Exception handler ranges carried forward from the root function.
    pub handlers: Vec<HandlerSnap>,
    /// Heap references installed into the `CodeCell` constant pool.
    pub constants: Vec<HeapRef>,
    /// Speculative dependencies to register and re-validate on install.
    pub dependencies: Vec<Dependency>,
}
const _: () = {
    const fn assert_send<T: Send>() {}
    assert_send::<Snapshot>();
    assert_send::<CompiledFunction>();
    assert_send::<Func>();
};
