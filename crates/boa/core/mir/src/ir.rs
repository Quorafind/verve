//! Core block-parameter SSA IR types for `boa_mir`.

use crate::effects::{AliasKinds, AliasSet, Effects};
use crate::index::{
    AllocId, BlockId, BuiltinId, FsId, FunctionRef, HeapRef, IndexVec, InstId, ProtectorId, Reg,
    ValueId,
};
use bitflags::bitflags;
use boa_jit_abi::{RawValue, RuntimeFn, ValueTag};
use core::fmt;
macro_rules! doc_enums {
    ($($name:ident => $edoc:literal { $($v:ident $(($($t:ty),*))? => $doc:literal),* $(,)? })*) => {$(
        #[doc = $edoc] #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
        pub enum $name { $(#[doc = $doc] $v $(($($t),*))?,)* }
    )*};
}
macro_rules! define_ops {
    (|$f:ident, $w:ident| $($name:ident($($arg:ident: $ty:ty),*) => ($ops:expr, $res:expr), $dty:expr, $eff:expr, $doc:literal, $visit:expr, $head:expr;)*) => {
        /// Complete MIR instruction opcode enum.
        #[derive(Debug, Clone, PartialEq, Eq, Hash)]
        pub enum Op { $(#[doc = $doc] $name($($ty),*),)* }
        impl Op {
            /// Returns the expected operand and result [`Repr`] signature of this operation.
            #[must_use] #[allow(unused_variables)] pub const fn expected_signature(&self) -> OpSignature { match self { $(Self::$name($($arg),*) => OpSignature { operands: $ops, result: $res },)* } }
            /// Returns the default [`TypeSet`] inferred for values produced by this operation.
            #[must_use] #[allow(unused_variables)] pub const fn default_type(&self) -> TypeSet { match self { $(Self::$name($($arg),*) => $dty,)* } }
            /// Computes the side-effect and memory-aliasing summary for this operation.
            #[must_use] #[allow(unused_variables)] pub const fn effects(&self) -> Effects { match self { $(Self::$name($($arg),*) => $eff,)* } }
            /// Visits every SSA [`ValueId`] operand consumed by this operation in order.
            #[allow(unused_variables)] pub fn visit_operands(&self, mut $f: impl FnMut(ValueId)) { match self { $(Self::$name($($arg),*) => { $visit; })* } }
            #[allow(unused_variables)] pub(crate) fn fmt_head(&self, $w: &mut fmt::Formatter<'_>) -> Result<bool, fmt::Error> { match self { $(Self::$name($($arg),*) => $head,)* } }
        }
    };
}
macro_rules! define_typeset {
    ($($c:ident = $v:expr, $doc:literal;)*) => {
        bitflags! {
            /// Bitset of JavaScript value types a MIR value may hold at runtime.
            #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
            pub struct TypeSet: u16 { $(#[doc = $doc] const $c = $v;)* }
        }
    };
}
/// Whole MIR function stored in flat arenas with block-parameter SSA form.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Func {
    /// Arena of basic blocks.
    pub blocks: IndexVec<BlockId, Block>,
    /// Arena of instructions referenced by blocks.
    pub insts: IndexVec<InstId, Inst>,
    /// Arena of SSA value metadata.
    pub values: IndexVec<ValueId, ValueData>,
    /// Arena of deoptimization frame states.
    pub frame_states: IndexVec<FsId, FrameState>,
    /// Arena of virtual allocations for scalar replacement materialization on deopt.
    pub allocations: IndexVec<AllocId, VirtualObject>,
    /// Entry basic block.
    pub entry: BlockId,
    /// Optional OSR entry `(block, loop_header_bytecode_offset)`.
    pub osr_entry: Option<(BlockId, u32)>,
    /// Optional canonical top-level [`FrameState`] for guards hoisted into `entry` before the
    /// jump to `osr_entry` (preserving exact virtual iterator slots without conflating `osr_buf`
    /// metadata slots like `this`/`env`/`args`).
    pub osr_entry_fs: Option<FsId>,
    /// Mapping `(fs_id, outer_try_pc)` for `FrameState`s emitted inside an enclosing outer
    /// `try/catch/finally` handler so thrown JS exceptions deoptimize to `outer_try_pc` and
    /// dispatch to the in-frame handler rather than unwinding out of the function.
    pub try_exc_pcs: Vec<(FsId, u32)>,
    /// Mapping `(fs_id, binding_indices)` for `FrameState`s captured while intra-block
    /// `GetLocator`/`GetNameAndLocator` entries are live on `CallFrame::binding_stack`.
    pub binding_stacks: Vec<(FsId, Box<[u32]>)>,
}

impl Func {
    /// Returns the enclosing outer-frame `try` bytecode PC for `fs`, if any.
    #[must_use]
    pub fn try_exc_pc(&self, fs: FsId) -> Option<u32> {
        self.try_exc_pcs
            .iter()
            .find_map(|&(id, pc)| (id == fs).then_some(pc))
    }

    /// Propagates any `try_exc_pcs` / `binding_stacks` mappings from `old_fs` to a cloned `new_fs`.
    pub fn propagate_try_exc_pc(&mut self, old_fs: FsId, new_fs: FsId) {
        if let Some(pc) = self.try_exc_pc(old_fs) {
            self.try_exc_pcs.push((new_fs, pc));
        }
        if let Some(stack) = self
            .binding_stacks
            .iter()
            .find_map(|(id, st)| (*id == old_fs).then(|| st.clone()))
        {
            self.binding_stacks.push((new_fs, stack));
        }
    }
}
/// Basic block with SSA parameters, linear instructions, and an explicit terminator.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Block {
    /// SSA values received from incoming predecessor edges.
    pub params: Vec<ValueId>,
    /// Ordered instructions executed inside this block.
    pub insts: Vec<InstId>,
    /// Control-flow terminator closing this block.
    pub term: Terminator,
}
/// Single MIR instruction inside a [`Block`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Inst {
    /// Operation performed by this instruction.
    pub op: Op,
    /// Optional SSA value produced by this instruction.
    pub result: Option<ValueId>,
    /// Optional deoptimization frame state attached to guards, calls, or GC points.
    pub fs: Option<FsId>,
}
/// Metadata associated with an SSA [`ValueId`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ValueData {
    /// Machine representation of the value.
    pub repr: Repr,
    /// Narrowed JavaScript type set known at runtime.
    pub ty: TypeSet,
    /// Defining instruction or block parameter.
    pub def: Def,
}
/// Complete representation signature of an [`Op`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OpSignature {
    /// Expected operand representations in [`Op::visit_operands`] order.
    pub operands: OperandRepr,
    /// Expected result representation, or `None` for void instructions.
    pub result: Option<Repr>,
}
doc_enums! {
    Def => "Defining site of an SSA value." { Inst(InstId) => "Produced by an instruction.", Param(BlockId, u16) => "Block parameter `(block, index)`." }
    Repr => "Machine-level representation of a MIR SSA value." { Tagged => "NaN-boxed 64-bit [`RawValue`].", Int32 => "Unboxed signed 32-bit integer.", Float64 => "Unboxed IEEE-754 double.", Bool => "Unboxed boolean (`i8`).", Word => "Raw pointer-sized word." }
    OnOverflow => "Overflow behavior for 32-bit integer arithmetic instructions." { Deopt => "Deoptimize on overflow or division failure.", Wrap => "Two's-complement wrapping arithmetic.", NoOverflow => "Proven not to overflow signed 32-bit range (enables address displacement folding)." }
    BitOp => "Bitwise and shift operators on unboxed 32-bit integers." { And => "`&`", Or => "`|`", Xor => "`^`", Shl => "`<<`", Shr => "`>>`", Ushr => "`>>>`" }
    IntCmp => "Comparison predicate on unboxed 32-bit integers." { Eq => "`==`", Ne => "`!=`", Lt => "signed `<`", Le => "signed `<=`", Gt => "signed `>`", Ge => "signed `>=`", Ult => "unsigned `<`", Ule => "unsigned `<=`", Ugt => "unsigned `>`", Uge => "unsigned `>=`" }
    FloatCmp => "Comparison predicate on unboxed IEEE-754 doubles." { Eq => "ordered `==`", Ne => "unordered or `!=`", Lt => "ordered `<`", Le => "ordered `<=`", Gt => "ordered `>`", Ge => "ordered `>=`" }
    FieldKind => "Backing storage class targeted by [`Op::LoadField`] and [`Op::StoreField`]." { Fixed => "Fixed in-object slot.", Dynamic => "Out-of-object dynamic slot array.", Context => "Closure environment context slot." }
    TypedArrayKind => "Typed array element encoding for [`Op::LoadTypedElement`] and [`Op::StoreTypedElement`]." { Int8 => "`Int8Array`", Uint8 => "`Uint8Array`", Uint8Clamped => "`Uint8ClampedArray`", Int16 => "`Int16Array`", Uint16 => "`Uint16Array`", Int32 => "`Int32Array`", Uint32 => "`Uint32Array`", Float32 => "`Float32Array`", Float64 => "`Float64Array`", BigInt64 => "`BigInt64Array`", BigUint64 => "`BigUint64Array`" }
    DeoptReason => "Diagnostic classification for deoptimization exits." { GuardFail => "Guard failed.", ShapeMismatch => "Shape mismatch.", TypeMismatch => "Type mismatch.", BoundsCheck => "Bounds check failed.", HoleCheck => "Unexpected hole.", Overflow => "Integer overflow.", DivisionByZero => "Division failure.", Invalidated => "Code invalidated.", OsrMismatch => "OSR guard mismatch.", Unreached => "Unreached fallback." }
    ConstVal => "Compile-time constant literal stored in MIR instructions or frame states." { Undefined => "`undefined`.", Null => "`null`.", Hole => "Internal hole.", Bool(bool) => "Unboxed bool.", Int32(i32) => "Unboxed `i32`.", Float64(u64) => "Raw `f64` bits.", Word(u64) => "Raw 64-bit word.", Heap(HeapRef) => "Snapshot heap ref.", Raw(RawValue) => "Encoded `RawValue`." }
    CallTarget => "Callee descriptor for [`Op::CallJs`]." { Dynamic(ValueId) => "Dynamic callable (`Tagged`).", Known(HeapRef) => "Monomorphic function ref.", Direct(FunctionRef) => "Direct function snapshot." }
    JsTypeTag => "Primitive NaN-box tag tested by [`IntrinsicOp::TestTypeTag`]." { Number => "`Int32` or `Float64`.", String => "External `JsString` or heap `StringCell`.", Boolean => "Boolean.", Undefined => "`undefined`.", Symbol => "`Symbol`.", BigInt => "`BigInt`." }
    ObjKindTest => "Heap-object `InstanceType` query lowered by [`IntrinsicOp::TestObjKind`] (`0` = false, `1` = true, `2` = cold fallback)." { TypeOfObject => "`typeof x === \"object\"` (including `null`).", TypeOfFunction => "`typeof x === \"function\"`.", TypeOfUndefined => "`typeof x === \"undefined\"` (with `annex-b` `IsHTMLDDA` fallback).", IsArray => "`Array.isArray(x)`." }
    IntrinsicOp => "Builtin operations lowered directly by the optimizing backend." { MathAbsF64(ValueId) => "`Math.abs`.", MathSqrtF64(ValueId) => "`Math.sqrt`.", MathFloorF64(ValueId) => "`Math.floor`.", MathCeilF64(ValueId) => "`Math.ceil`.", MathTruncF64(ValueId) => "`Math.trunc`.", MathImulI32(ValueId, ValueId) => "`Math.imul`.", MathClz32I32(ValueId) => "`Math.clz32`.", ArrayLength(ValueId) => "Array `length`.", SetArrayLength(ValueId, ValueId) => "Writes `ArrayObjectCell::length`.", InitArrayHeader(ValueId, ValueId) => "Initializes `ArrayObjectCell` `length` and writable flag.", StringLength(ValueId) => "String `length`.", StringConcat(ValueId, ValueId) => "String concat.", StringChar(ValueId, ValueId) => "Loads canonical 1-byte Latin-1 `StringCell` at `(str, index)` or deopts on non-Latin-1.", Latin1CharByte(ValueId) => "Reads single Latin-1 byte (`0..=255`) from a 1-byte Latin-1 `StringCell`.", StringEqShortLatin1(ValueId, u8, u64) => "Inline strict equality against a `0..=8`-byte Latin-1 literal (`0` = false, `1` = true, `2` = slow fallback).", Latin1StartsWithConst(ValueId, u8, u64) => "Inline Latin-1 prefix check against a `1..=8`-byte constant (`0` = false, `1` = true, `2` = slow fallback).", TestTypeTag(ValueId, JsTypeTag) => "Branchless NaN-box tag test returning `Repr::Bool`.", TestObjKind(ValueId, ObjKindTest) => "Object `InstanceType` test returning `Repr::Int32` (`0` = false, `1` = true, `2` = slow fallback).", LoadIterSecondVal => "Reads `JitContext::iter_second_val` produced by paired `[k, v]` iterator step." }
    FsValue => "Abstract value recorded in a [`FrameState`] or [`VirtualObject`] for deoptimization." { Value(ValueId) => "Live SSA value.", Const(ConstVal) => "Compile-time constant.", Materialize(AllocId) => "Virtual allocation.", Undefined => "`undefined`.", OptimizedOut => "Dead unobservable slot." }
    OperandRepr => "Constraint on operand [`Repr`]s in [`Op::visit_operands`] order." { Fixed(&'static [Repr]) => "Fixed positional reprs.", Uniform(Repr) => "Uniform repr for all operands." }
}
define_typeset! {
    UNDEFINED = 1 << 0, "`undefined`."; NULL = 1 << 1, "`null`."; BOOL = 1 << 2, "Boolean.";
    INT32 = 1 << 3, "`Int32`."; DOUBLE = 1 << 4, "`Float64`."; STRING = 1 << 5, "String.";
    SYMBOL = 1 << 6, "Symbol."; BIGINT = 1 << 7, "`BigInt`."; OBJECT = 1 << 8, "Object.";
    HOLE = 1 << 9, "Internal hole."; NUMBER = 0b00_0001_1000, "`INT32 | DOUBLE`.";
    ANY_JS = 0b01_1111_1111, "Any JS value."; ANY = 0b11_1111_1111, "Any value incl. `HOLE`.";
}
impl fmt::Display for Repr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Tagged => "tagged",
            Self::Int32 => "i32",
            Self::Float64 => "f64",
            Self::Bool => "bool",
            Self::Word => "word",
        })
    }
}
impl TypeSet {
    /// Converts a NaN-boxed [`ValueTag`] into its singleton [`TypeSet`].
    #[must_use]
    pub const fn from_value_tag(tag: ValueTag) -> Self {
        match tag {
            ValueTag::Float64 => Self::DOUBLE,
            ValueTag::Int32 => Self::INT32,
            ValueTag::Bool => Self::BOOL,
            ValueTag::Null => Self::NULL,
            ValueTag::Undefined => Self::UNDEFINED,
            ValueTag::Hole => Self::HOLE,
            ValueTag::Object => Self::OBJECT,
            ValueTag::String | ValueTag::HeapString => Self::STRING,
            ValueTag::Symbol => Self::SYMBOL,
            ValueTag::BigInt => Self::BIGINT,
        }
    }
}
impl ConstVal {
    /// Returns `(repr, default_type)` produced by [`Op::Const`] for this constant.
    #[must_use]
    pub const fn repr_and_type(self) -> (Repr, TypeSet) {
        match self {
            Self::Undefined => (Repr::Tagged, TypeSet::UNDEFINED),
            Self::Null => (Repr::Tagged, TypeSet::NULL),
            Self::Hole => (Repr::Tagged, TypeSet::HOLE),
            Self::Bool(_) => (Repr::Bool, TypeSet::BOOL),
            Self::Int32(_) => (Repr::Int32, TypeSet::INT32),
            Self::Float64(_) => (Repr::Float64, TypeSet::DOUBLE),
            Self::Word(_) => (Repr::Word, TypeSet::empty()),
            Self::Heap(_) => (Repr::Tagged, TypeSet::ANY_JS),
            Self::Raw(raw) => (Repr::Tagged, TypeSet::from_value_tag(raw.tag())),
        }
    }
}
impl TypedArrayKind {
    /// Returns `(repr, element_type)` for this typed array element kind.
    #[must_use]
    pub const fn repr_and_type(self) -> (Repr, TypeSet) {
        use TypedArrayKind as K;
        match self {
            K::Uint32 | K::Float32 | K::Float64 => (Repr::Float64, TypeSet::DOUBLE),
            K::BigInt64 | K::BigUint64 => (Repr::Tagged, TypeSet::BIGINT),
            K::Int8 | K::Uint8 | K::Uint8Clamped | K::Int16 | K::Uint16 | K::Int32 => {
                (Repr::Int32, TypeSet::INT32)
            }
        }
    }

    /// Returns the `u8` ABI discriminant stored in `TypedArrayObjectCell::kind`.
    #[must_use]
    pub const fn abi_tag(self) -> u8 {
        match self {
            Self::Int8 => 0,
            Self::Uint8 => 1,
            Self::Uint8Clamped => 2,
            Self::Int16 => 3,
            Self::Uint16 => 4,
            Self::Int32 => 5,
            Self::Uint32 => 6,
            Self::BigInt64 => 7,
            Self::BigUint64 => 8,
            Self::Float32 => 10,
            Self::Float64 => 11,
        }
    }
}
impl OpSignature {
    /// Returns the expected [`Repr`] for operand `index`, if defined.
    #[must_use]
    pub const fn operand_repr(self, index: usize) -> Option<Repr> {
        match self.operands {
            OperandRepr::Fixed(s) if index < s.len() => Some(s[index]),
            OperandRepr::Fixed(_) => None,
            OperandRepr::Uniform(r) => Some(r),
        }
    }
}
use OperandRepr::{Fixed as Fx, Uniform as Un};
define_ops! { |f, w|
    Const(c: ConstVal) => (Fx(&[]), Some(c.repr_and_type().0)), c.repr_and_type().1, Effects::PURE, "Materializes a constant literal.", {}, write!(w, "{c}").map(|()| false);
    Param(i: u16) => (Fx(&[]), Some(Repr::Tagged)), TypeSet::ANY_JS, Effects::PURE, "Reads formal parameter.", {}, write!(w, "param {i}").map(|()| false);
    LoadFrameReg(r: Reg) => (Fx(&[]), Some(Repr::Tagged)), TypeSet::ANY, Effects::PURE, "Reads bytecode register at OSR entry.", {}, write!(w, "load.frame_reg {r}").map(|()| false);
    GuardShape(o: ValueId, s: HeapRef) => (Fx(&[Repr::Tagged]), None), TypeSet::empty(), Effects::mk(AliasSet::from_kinds(AliasKinds::GLOBAL), AliasSet::NONE, false, false, true), "Checks `(obj, shape)` hidden shape.", f(*o), write!(w, "guard.shape {o}, {s}").map(|()| false);
    TestShape(o: ValueId, s: HeapRef) => (Fx(&[Repr::Tagged]), Some(Repr::Bool)), TypeSet::BOOL, Effects::read(AliasSet::from_kinds(AliasKinds::GLOBAL)), "Tests whether `(obj, shape)` matches hidden shape without deoptimizing.", f(*o), write!(w, "test.shape {o}, {s}").map(|()| false);
    TestShapeDynamic(o: ValueId, s: ValueId) => (Fx(&[Repr::Tagged, Repr::Tagged]), Some(Repr::Bool)), TypeSet::BOOL, Effects::read(AliasSet::from_kinds(AliasKinds::GLOBAL)), "Tests whether `obj` matches dynamic tagged `ShapeCell` `s` without deoptimizing.", { f(*o); f(*s) }, w.write_str("test.shape.dyn").map(|()| true);
    ToBool(v: ValueId) => (Fx(&[Repr::Tagged]), Some(Repr::Bool)), TypeSet::BOOL, Effects::DEOPT, "Fast-path JS `ToBoolean` for booleans, nullish, numbers, symbols, and non-host objects.", f(*v), w.write_str("to_bool").map(|()| true);
    GuardInt32(v: ValueId) => (Fx(&[Repr::Tagged]), None), TypeSet::empty(), Effects::DEOPT, "Checks `Int32` tag.", f(*v), w.write_str("guard.int32").map(|()| true);
    GuardNumber(v: ValueId) => (Fx(&[Repr::Tagged]), None), TypeSet::empty(), Effects::DEOPT, "Checks numeric tag.", f(*v), w.write_str("guard.number").map(|()| true);
    GuardString(v: ValueId) => (Fx(&[Repr::Tagged]), None), TypeSet::empty(), Effects::DEOPT, "Checks string tag.", f(*v), w.write_str("guard.string").map(|()| true);
    GuardObject(v: ValueId) => (Fx(&[Repr::Tagged]), None), TypeSet::empty(), Effects::DEOPT, "Checks heap object tag.", f(*v), w.write_str("guard.object").map(|()| true);
    GuardBounds(i: ValueId, l: ValueId) => (Fx(&[Repr::Int32, Repr::Int32]), None), TypeSet::empty(), Effects::DEOPT, "Checks `0 <= index < length`.", { f(*i); f(*l) }, w.write_str("guard.bounds").map(|()| true);
    GuardNotHole(v: ValueId) => (Fx(&[Repr::Tagged]), None), TypeSet::empty(), Effects::DEOPT, "Checks value is not `HOLE`.", f(*v), w.write_str("guard.not_hole").map(|()| true);
    GuardNotRc(v: ValueId) => (Fx(&[Repr::Tagged]), None), TypeSet::empty(), Effects::DEOPT, "Checks value is not an external refcounted leaf (`String`/`Symbol`/`BigInt`).", f(*v), w.write_str("guard.not_rc").map(|()| true);
    TestNotRc(v: ValueId) => (Fx(&[Repr::Tagged]), Some(Repr::Bool)), TypeSet::BOOL, Effects::PURE, "Tests whether value is not an external refcounted leaf without deoptimizing.", f(*v), w.write_str("test.not_rc").map(|()| true);
    GuardDenseArray(o: ValueId) => (Fx(&[Repr::Tagged]), None), TypeSet::empty(), Effects::mk(AliasSet::from_kinds(AliasKinds::GLOBAL), AliasSet::NONE, false, false, true), "Checks `(obj)` is an `Array` with dense `ElementsKind`.", f(*o), w.write_str("guard.dense_array").map(|()| true);
    TestDenseArray(o: ValueId, p: HeapRef) => (Fx(&[Repr::Tagged]), Some(Repr::Bool)), TypeSet::BOOL, Effects::read(AliasSet::from_kinds(AliasKinds::GLOBAL)), "Tests whether `(obj)` is a dense `Array` inheriting directly from `expected_proto`.", f(*o), write!(w, "test.dense_array {o}, {p}").map(|()| false);
    GuardDenseStore(o: ValueId, e: ValueId, v: ValueId) => (Fx(&[Repr::Tagged, Repr::Tagged, Repr::Tagged]), None), TypeSet::empty(), Effects::mk(AliasSet::from_kinds(AliasKinds::GLOBAL.union(AliasKinds::ELEMENTS)), AliasSet::NONE, false, false, true), "Checks dense array `(obj, elems, val)` can store in place without shape/COW transition.", { f(*o); f(*e); f(*v) }, w.write_str("guard.dense_store").map(|()| true);
    TestDenseStore(o: ValueId, e: ValueId, v: ValueId) => (Fx(&[Repr::Tagged, Repr::Tagged, Repr::Tagged]), Some(Repr::Bool)), TypeSet::BOOL, Effects::read(AliasSet::from_kinds(AliasKinds::GLOBAL.union(AliasKinds::ELEMENTS))), "Tests whether dense array `(obj, elems, val)` can store in place without deoptimizing.", { f(*o); f(*e); f(*v) }, w.write_str("test.dense_store").map(|()| true);
    GuardFunction(c: ValueId, e: HeapRef) => (Fx(&[Repr::Tagged]), None), TypeSet::empty(), Effects::DEOPT, "Checks `(callee, expected_fn)`.", f(*c), write!(w, "guard.function {c}, {e}").map(|()| false);
    GuardValidity(c: HeapRef) => (Fx(&[]), None), TypeSet::empty(), Effects::mk(AliasSet::from_kinds(AliasKinds::GLOBAL), AliasSet::NONE, false, false, true), "Checks a prototype `ValidityCell`.", {}, write!(w, "guard.validity {c}").map(|()| false);
    GuardProtector(p: ProtectorId) => (Fx(&[]), None), TypeSet::empty(), Effects::mk(AliasSet::from_kinds(AliasKinds::GLOBAL), AliasSet::NONE, false, false, true), "Checks a realm protector cell.", {}, write!(w, "guard.protector {p}").map(|()| false);
    UnboxInt32(v: ValueId) => (Fx(&[Repr::Tagged]), Some(Repr::Int32)), TypeSet::INT32, Effects::PURE, "Unboxes a guarded `Int32`.", f(*v), w.write_str("unbox.i32").map(|()| true);
    UnboxFloat64(v: ValueId) => (Fx(&[Repr::Tagged]), Some(Repr::Float64)), TypeSet::DOUBLE, Effects::PURE, "Unboxes a guarded numeric value.", f(*v), w.write_str("unbox.f64").map(|()| true);
    BoxInt32(v: ValueId) => (Fx(&[Repr::Int32]), Some(Repr::Tagged)), TypeSet::INT32, Effects::PURE, "NaN-boxes an `Int32`.", f(*v), w.write_str("box.i32").map(|()| true);
    BoxFloat64(v: ValueId) => (Fx(&[Repr::Float64]), Some(Repr::Tagged)), TypeSet::DOUBLE, Effects::PURE, "NaN-boxes a `Float64`.", f(*v), w.write_str("box.f64").map(|()| true);
    Int32ToFloat64(v: ValueId) => (Fx(&[Repr::Int32]), Some(Repr::Float64)), TypeSet::DOUBLE, Effects::PURE, "Converts `Int32` to `Float64`.", f(*v), w.write_str("i32_to_f64").map(|()| true);
    Uint32ToFloat64(v: ValueId) => (Fx(&[Repr::Int32]), Some(Repr::Float64)), TypeSet::DOUBLE, Effects::PURE, "Converts unsigned `Uint32` bits in `Int32` to `Float64`.", f(*v), w.write_str("u32_to_f64").map(|()| true);
    TruncateToInt32(v: ValueId) => (Fx(&[Repr::Float64]), Some(Repr::Int32)), TypeSet::INT32, Effects::PURE, "Truncates `Float64` to `Int32`.", f(*v), w.write_str("trunc.i32").map(|()| true);
    AddI32(a: ValueId, b: ValueId, o: OnOverflow) => (Fx(&[Repr::Int32, Repr::Int32]), Some(Repr::Int32)), TypeSet::INT32, match *o { OnOverflow::Deopt => Effects::DEOPT, OnOverflow::Wrap | OnOverflow::NoOverflow => Effects::PURE }, "32-bit signed addition.", { f(*a); f(*b) }, write!(w, "add.i32.{}", match *o { OnOverflow::Deopt => "deopt", OnOverflow::Wrap => "wrap", OnOverflow::NoOverflow => "nsw" }).map(|()| true);
    SubI32(a: ValueId, b: ValueId, o: OnOverflow) => (Fx(&[Repr::Int32, Repr::Int32]), Some(Repr::Int32)), TypeSet::INT32, match *o { OnOverflow::Deopt => Effects::DEOPT, OnOverflow::Wrap | OnOverflow::NoOverflow => Effects::PURE }, "32-bit signed subtraction.", { f(*a); f(*b) }, write!(w, "sub.i32.{}", match *o { OnOverflow::Deopt => "deopt", OnOverflow::Wrap => "wrap", OnOverflow::NoOverflow => "nsw" }).map(|()| true);
    MulI32(a: ValueId, b: ValueId, o: OnOverflow) => (Fx(&[Repr::Int32, Repr::Int32]), Some(Repr::Int32)), TypeSet::INT32, match *o { OnOverflow::Deopt => Effects::DEOPT, OnOverflow::Wrap | OnOverflow::NoOverflow => Effects::PURE }, "32-bit signed multiplication.", { f(*a); f(*b) }, write!(w, "mul.i32.{}", match *o { OnOverflow::Deopt => "deopt", OnOverflow::Wrap => "wrap", OnOverflow::NoOverflow => "nsw" }).map(|()| true);
    DivI32(a: ValueId, b: ValueId, o: OnOverflow) => (Fx(&[Repr::Int32, Repr::Int32]), Some(Repr::Int32)), TypeSet::INT32, match *o { OnOverflow::Deopt => Effects::DEOPT, OnOverflow::Wrap | OnOverflow::NoOverflow => Effects::PURE }, "32-bit signed division.", { f(*a); f(*b) }, write!(w, "div.i32.{}", match *o { OnOverflow::Deopt => "deopt", OnOverflow::Wrap => "wrap", OnOverflow::NoOverflow => "nsw" }).map(|()| true);
    ModI32(a: ValueId, b: ValueId, o: OnOverflow) => (Fx(&[Repr::Int32, Repr::Int32]), Some(Repr::Int32)), TypeSet::INT32, match *o { OnOverflow::Deopt => Effects::DEOPT, OnOverflow::Wrap | OnOverflow::NoOverflow => Effects::PURE }, "32-bit signed remainder.", { f(*a); f(*b) }, write!(w, "mod.i32.{}", match *o { OnOverflow::Deopt => "deopt", OnOverflow::Wrap => "wrap", OnOverflow::NoOverflow => "nsw" }).map(|()| true);
    BitOpI32(op: BitOp, a: ValueId, b: ValueId) => (Fx(&[Repr::Int32, Repr::Int32]), Some(Repr::Int32)), TypeSet::INT32, Effects::PURE, "32-bit bitwise/shift op.", { f(*a); f(*b) }, write!(w, "bit.{op:?}").map(|()| true);
    AddF64(a: ValueId, b: ValueId) => (Fx(&[Repr::Float64, Repr::Float64]), Some(Repr::Float64)), TypeSet::DOUBLE, Effects::PURE, "IEEE-754 double addition.", { f(*a); f(*b) }, w.write_str("add.f64").map(|()| true);
    SubF64(a: ValueId, b: ValueId) => (Fx(&[Repr::Float64, Repr::Float64]), Some(Repr::Float64)), TypeSet::DOUBLE, Effects::PURE, "IEEE-754 double subtraction.", { f(*a); f(*b) }, w.write_str("sub.f64").map(|()| true);
    MulF64(a: ValueId, b: ValueId) => (Fx(&[Repr::Float64, Repr::Float64]), Some(Repr::Float64)), TypeSet::DOUBLE, Effects::PURE, "IEEE-754 double multiplication.", { f(*a); f(*b) }, w.write_str("mul.f64").map(|()| true);
    DivF64(a: ValueId, b: ValueId) => (Fx(&[Repr::Float64, Repr::Float64]), Some(Repr::Float64)), TypeSet::DOUBLE, Effects::PURE, "IEEE-754 double division.", { f(*a); f(*b) }, w.write_str("div.f64").map(|()| true);
    CmpI32(op: IntCmp, a: ValueId, b: ValueId) => (Fx(&[Repr::Int32, Repr::Int32]), Some(Repr::Bool)), TypeSet::BOOL, Effects::PURE, "32-bit integer comparison.", { f(*a); f(*b) }, write!(w, "cmp.i32.{op:?}").map(|()| true);
    CmpF64(op: FloatCmp, a: ValueId, b: ValueId) => (Fx(&[Repr::Float64, Repr::Float64]), Some(Repr::Bool)), TypeSet::BOOL, Effects::PURE, "IEEE-754 double comparison.", { f(*a); f(*b) }, write!(w, "cmp.f64.{op:?}").map(|()| true);
    CmpTaggedIdentity(a: ValueId, b: ValueId) => (Fx(&[Repr::Tagged, Repr::Tagged]), Some(Repr::Bool)), TypeSet::BOOL, Effects::PURE, "Bit-identity tagged comparison.", { f(*a); f(*b) }, w.write_str("cmp.id").map(|()| true);
    LoadField(o: ValueId, k: FieldKind, off: u32, r: Repr) => (Fx(&[Repr::Tagged]), Some(*r)), TypeSet::ANY, Effects::read(match *k { FieldKind::Fixed => AliasSet::fixed_slot(*off), FieldKind::Dynamic => AliasSet::from_kinds(AliasKinds::DYNAMIC_SLOT), FieldKind::Context => AliasSet::context_slot(*off) }), "Loads `(obj, kind, offset, repr)`.", f(*o), write!(w, "load.field.{k:?} {o}[{off}]:{r}").map(|()| false);
    StoreField(o: ValueId, k: FieldKind, off: u32, v: ValueId, wb: bool) => (Fx(&[Repr::Tagged, Repr::Tagged]), None), TypeSet::empty(), Effects::write(match *k { FieldKind::Fixed => AliasSet::fixed_slot(*off), FieldKind::Dynamic => AliasSet::from_kinds(AliasKinds::DYNAMIC_SLOT), FieldKind::Context => AliasSet::context_slot(*off) }), "Stores `(obj, kind, offset, value, barrier)`.", { f(*o); f(*v) }, write!(w, "store.field.{k:?}{} {o}[{off}], {v}", if *wb { ".wb" } else { "" }).map(|()| false);
    StoreFieldRc(o: ValueId, off: u32, v: ValueId) => (Fx(&[Repr::Tagged, Repr::Tagged]), None), TypeSet::empty(), Effects::write(AliasSet::fixed_slot(*off)), "Stores possibly-RC value into fixed in-object slot `(obj, offset, value)` with zero GC.", { f(*o); f(*v) }, write!(w, "store.field.rc {o}[{off}], {v}").map(|()| false);
    StoreFieldChecked(o: ValueId, off: u32, v: ValueId, wb: bool, check_val: bool) => (Fx(&[Repr::Tagged, Repr::Tagged]), None), TypeSet::empty(), Effects::write(AliasSet::fixed_slot(*off)), "Single-op RC-checked fixed in-object store `(obj, offset, value, barrier, check_val)` with cold RC fallback and zero GC.", { f(*o); f(*v) }, write!(w, "store.field.chk{}{} {o}[{off}], {v}", if *wb { ".wb" } else { "" }, if *check_val { ".cv" } else { "" }).map(|()| false);
    LoadElement(o: ValueId, i: ValueId) => (Fx(&[Repr::Tagged, Repr::Int32]), Some(Repr::Tagged)), TypeSet::ANY, Effects::read(AliasSet::from_kinds(AliasKinds::ELEMENTS)), "Loads dense element `(obj, index)`.", { f(*o); f(*i) }, w.write_str("load.elem").map(|()| true);
    StoreElement(o: ValueId, i: ValueId, v: ValueId, wb: bool) => (Fx(&[Repr::Tagged, Repr::Int32, Repr::Tagged]), None), TypeSet::empty(), Effects::write(AliasSet::from_kinds(AliasKinds::ELEMENTS)), "Stores dense element `(obj, index, value, barrier)`.", { f(*o); f(*i); f(*v) }, write!(w, "store.elem{} {o}[{i}], {v}", if *wb { ".wb" } else { "" }).map(|()| false);
    LoadTypedElement(o: ValueId, i: ValueId, k: TypedArrayKind) => (Fx(&[Repr::Tagged, Repr::Int32]), Some(k.repr_and_type().0)), k.repr_and_type().1, Effects::read(AliasSet::from_kinds(AliasKinds::TYPED_DATA)), "Loads typed element `(obj, index, kind)`.", { f(*o); f(*i) }, write!(w, "load.typed.{k:?}").map(|()| true);
    StoreTypedElement(o: ValueId, i: ValueId, v: ValueId, k: TypedArrayKind) => (Fx(match k.repr_and_type().0 { Repr::Int32 => &[Repr::Tagged, Repr::Int32, Repr::Int32], Repr::Float64 => &[Repr::Tagged, Repr::Int32, Repr::Float64], Repr::Tagged | Repr::Bool | Repr::Word => &[Repr::Tagged, Repr::Int32, Repr::Tagged] }), None), TypeSet::empty(), Effects::write(AliasSet::from_kinds(AliasKinds::TYPED_DATA)), "Stores typed element `(obj, index, value, kind)`.", { f(*o); f(*i); f(*v) }, write!(w, "store.typed.{k:?}").map(|()| true);
    LoadTypedData(o: ValueId, k: TypedArrayKind) => (Fx(&[Repr::Tagged]), Some(Repr::Word)), TypeSet::empty(), Effects::mk(AliasSet::from_kinds(AliasKinds::GLOBAL), AliasSet::NONE, false, false, true), "Guards non-detached typed array `(obj, kind)` and returns raw data pointer.", f(*o), write!(w, "load.typed_data.{k:?}").map(|()| true);
    LoadTypedLength(o: ValueId) => (Fx(&[Repr::Tagged]), Some(Repr::Int32)), TypeSet::INT32, Effects::mk(AliasSet::from_kinds(AliasKinds::GLOBAL), AliasSet::NONE, false, false, true), "Loads non-negative `i32` length of a guarded typed array.", f(*o), w.write_str("load.typed_len").map(|()| true);
    LoadTypedRaw(p: ValueId, i: ValueId, k: TypedArrayKind) => (Fx(&[Repr::Word, Repr::Int32]), Some(k.repr_and_type().0)), k.repr_and_type().1, Effects::read(AliasSet::from_kinds(AliasKinds::TYPED_DATA)), "Loads typed element from raw pointer `(ptr, index, kind)`.", { f(*p); f(*i) }, write!(w, "load.typed_raw.{k:?}").map(|()| true);
    StoreTypedRaw(p: ValueId, i: ValueId, v: ValueId, k: TypedArrayKind) => (Fx(match k.repr_and_type().0 { Repr::Int32 => &[Repr::Word, Repr::Int32, Repr::Int32], Repr::Float64 => &[Repr::Word, Repr::Int32, Repr::Float64], Repr::Tagged | Repr::Bool | Repr::Word => &[Repr::Word, Repr::Int32, Repr::Tagged] }), None), TypeSet::empty(), Effects::write(AliasSet::from_kinds(AliasKinds::TYPED_DATA)), "Stores typed element to raw pointer `(ptr, index, value, kind)`.", { f(*p); f(*i); f(*v) }, write!(w, "store.typed_raw.{k:?}").map(|()| true);
    Allocate(s: HeapRef, w_sz: u16) => (Fx(&[]), Some(Repr::Tagged)), TypeSet::OBJECT, Effects::mk(AliasSet::NONE, AliasSet::NONE, true, false, false), "Allocates a heap cell `(shape, words)`.", {}, write!(w, "alloc {s}, words={w_sz}").map(|()| false);
    AllocElements(shape_word: ValueId, cap: u16) => (Fx(&[Repr::Word]), Some(Repr::Tagged)), TypeSet::OBJECT, Effects::mk(AliasSet::NONE, AliasSet::NONE, true, false, false), "Allocates a dense `ElementsCell` `(shape_word, cap)` initialized to `HOLE`.", { f(*shape_word) }, write!(w, "alloc.elements cap={cap}").map(|()| true);
    StoreHeaderShape(o: ValueId, s: HeapRef) => (Fx(&[Repr::Tagged]), None), TypeSet::empty(), Effects::write(AliasSet::from_kinds(AliasKinds::GLOBAL)), "Updates an object's `ObjectHeader::shape` word `(object, shape)` with write barrier.", { f(*o) }, write!(w, "store.shape {s}").map(|()| true);
    CallSelf(args: Vec<ValueId>) => (Un(Repr::Tagged), Some(Repr::Tagged)), TypeSet::ANY_JS, Effects::CALL, "Direct native self-recursive call `(args)`.", { for &a in args { f(a); } }, w.write_str("call.self").map(|()| true);
    CallJs(t: CallTarget, r: ValueId, args: Vec<ValueId>) => (Un(Repr::Tagged), Some(Repr::Tagged)), TypeSet::ANY_JS, Effects::CALL, "Calls JS `(target, receiver, args)`.", { if let CallTarget::Dynamic(v) = *t { f(v); } f(*r); for &a in args { f(a); } }, match *t { CallTarget::Dynamic(_) => w.write_str("call.js"), CallTarget::Known(h) => write!(w, "call.js {h}"), CallTarget::Direct(d) => write!(w, "call.js {d}") }.map(|()| true);
    CallRuntime(rt: RuntimeFn, args: Vec<ValueId>) => (Un(Repr::Tagged), Some(Repr::Tagged)), TypeSet::ANY, match *rt { RuntimeFn::GetActualArgc => Effects::PURE, RuntimeFn::TypeOf | RuntimeFn::StrictEq | RuntimeFn::GetActualArg => Effects::read(AliasSet::from_kinds(AliasKinds::GLOBAL)), RuntimeFn::MapGet | RuntimeFn::MapHas | RuntimeFn::SetHas | RuntimeFn::WeakMapGet | RuntimeFn::WeakMapHas => Effects::mk(AliasSet::from_kinds(AliasKinds::GLOBAL), AliasSet::NONE, false, true, false), RuntimeFn::MapSet | RuntimeFn::MapDelete | RuntimeFn::SetAdd | RuntimeFn::SetDelete | RuntimeFn::WeakMapSet | RuntimeFn::WeakMapDelete => Effects::mk(AliasSet::from_kinds(AliasKinds::GLOBAL), AliasSet::from_kinds(AliasKinds::GLOBAL), false, true, false), _ => Effects::CALL }, "Calls runtime helper `(func, args)`.", { for &a in args { f(a); } }, write!(w, "call.rt {rt:?}").map(|()| true);
    CallNative(b: BuiltinId, r: ValueId, args: Vec<ValueId>) => (Un(Repr::Tagged), Some(Repr::Tagged)), TypeSet::ANY_JS, Effects::CALL, "Calls builtin `(builtin, receiver, args)`.", { f(*r); for &a in args { f(a); } }, write!(w, "call.native {b}").map(|()| true);
    Intrinsic(op: IntrinsicOp) => (match *op { IntrinsicOp::LoadIterSecondVal => Fx(&[]), IntrinsicOp::ArrayLength(_) | IntrinsicOp::StringLength(_) | IntrinsicOp::Latin1CharByte(_) | IntrinsicOp::StringEqShortLatin1(..) | IntrinsicOp::Latin1StartsWithConst(..) | IntrinsicOp::TestTypeTag(..) | IntrinsicOp::TestObjKind(..) => Fx(&[Repr::Tagged]), IntrinsicOp::SetArrayLength(..) | IntrinsicOp::InitArrayHeader(..) | IntrinsicOp::StringChar(..) => Fx(&[Repr::Tagged, Repr::Int32]), IntrinsicOp::StringConcat(..) => Fx(&[Repr::Tagged, Repr::Tagged]), IntrinsicOp::MathAbsF64(_) | IntrinsicOp::MathSqrtF64(_) | IntrinsicOp::MathFloorF64(_) | IntrinsicOp::MathCeilF64(_) | IntrinsicOp::MathTruncF64(_) => Fx(&[Repr::Float64]), IntrinsicOp::MathImulI32(..) => Fx(&[Repr::Int32, Repr::Int32]), IntrinsicOp::MathClz32I32(_) => Fx(&[Repr::Int32]) }, Some(match *op { IntrinsicOp::TestTypeTag(..) => Repr::Bool, IntrinsicOp::ArrayLength(_) | IntrinsicOp::SetArrayLength(..) | IntrinsicOp::InitArrayHeader(..) | IntrinsicOp::StringLength(_) | IntrinsicOp::Latin1CharByte(_) | IntrinsicOp::StringEqShortLatin1(..) | IntrinsicOp::Latin1StartsWithConst(..) | IntrinsicOp::MathImulI32(..) | IntrinsicOp::MathClz32I32(_) | IntrinsicOp::TestObjKind(..) => Repr::Int32, IntrinsicOp::StringConcat(..) | IntrinsicOp::StringChar(..) | IntrinsicOp::LoadIterSecondVal => Repr::Tagged, IntrinsicOp::MathAbsF64(_) | IntrinsicOp::MathSqrtF64(_) | IntrinsicOp::MathFloorF64(_) | IntrinsicOp::MathCeilF64(_) | IntrinsicOp::MathTruncF64(_) => Repr::Float64 })), match *op { IntrinsicOp::TestTypeTag(..) => TypeSet::BOOL, IntrinsicOp::ArrayLength(_) | IntrinsicOp::SetArrayLength(..) | IntrinsicOp::InitArrayHeader(..) | IntrinsicOp::StringLength(_) | IntrinsicOp::Latin1CharByte(_) | IntrinsicOp::StringEqShortLatin1(..) | IntrinsicOp::Latin1StartsWithConst(..) | IntrinsicOp::MathImulI32(..) | IntrinsicOp::MathClz32I32(_) | IntrinsicOp::TestObjKind(..) => TypeSet::INT32, IntrinsicOp::StringConcat(..) | IntrinsicOp::StringChar(..) => TypeSet::STRING, IntrinsicOp::LoadIterSecondVal => TypeSet::ANY_JS, IntrinsicOp::MathAbsF64(_) | IntrinsicOp::MathSqrtF64(_) | IntrinsicOp::MathFloorF64(_) | IntrinsicOp::MathCeilF64(_) | IntrinsicOp::MathTruncF64(_) => TypeSet::DOUBLE }, match *op { IntrinsicOp::ArrayLength(_) => Effects::read(AliasSet::from_kinds(AliasKinds::ARRAY_LENGTH)), IntrinsicOp::SetArrayLength(..) | IntrinsicOp::InitArrayHeader(..) => Effects::write(AliasSet::from_kinds(AliasKinds::ARRAY_LENGTH)), IntrinsicOp::StringConcat(..) => Effects::mk(AliasSet::NONE, AliasSet::NONE, true, true, false), IntrinsicOp::StringChar(..) => Effects::DEOPT, IntrinsicOp::TestObjKind(..) | IntrinsicOp::LoadIterSecondVal => Effects::read(AliasSet::from_kinds(AliasKinds::GLOBAL)), IntrinsicOp::MathAbsF64(_) | IntrinsicOp::MathSqrtF64(_) | IntrinsicOp::MathFloorF64(_) | IntrinsicOp::MathCeilF64(_) | IntrinsicOp::MathTruncF64(_) | IntrinsicOp::MathImulI32(..) | IntrinsicOp::MathClz32I32(_) | IntrinsicOp::StringLength(_) | IntrinsicOp::Latin1CharByte(_) | IntrinsicOp::StringEqShortLatin1(..) | IntrinsicOp::Latin1StartsWithConst(..) | IntrinsicOp::TestTypeTag(..) => Effects::PURE }, "Executes a compiler-recognized intrinsic.", match *op { IntrinsicOp::LoadIterSecondVal => {} IntrinsicOp::StringConcat(a, b) | IntrinsicOp::StringChar(a, b) | IntrinsicOp::MathImulI32(a, b) | IntrinsicOp::SetArrayLength(a, b) | IntrinsicOp::InitArrayHeader(a, b) => { f(a); f(b); } IntrinsicOp::MathAbsF64(v) | IntrinsicOp::MathSqrtF64(v) | IntrinsicOp::MathFloorF64(v) | IntrinsicOp::MathCeilF64(v) | IntrinsicOp::MathTruncF64(v) | IntrinsicOp::MathClz32I32(v) | IntrinsicOp::ArrayLength(v) | IntrinsicOp::StringLength(v) | IntrinsicOp::Latin1CharByte(v) | IntrinsicOp::StringEqShortLatin1(v, _, _) | IntrinsicOp::Latin1StartsWithConst(v, _, _) | IntrinsicOp::TestTypeTag(v, _) | IntrinsicOp::TestObjKind(v, _) => f(v) }, write!(w, "intrinsic.{op:?}").map(|()| false);
}
/// Control-flow terminator closing a [`Block`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Terminator {
    /// Unconditional branch passing `args` to `target`.
    Jump {
        /// Destination block.
        target: BlockId,
        /// Arguments matching `target.params`.
        args: Vec<ValueId>,
    },
    /// Conditional branch on an unboxed `Repr::Bool` condition.
    Branch {
        /// Condition value (`Repr::Bool`).
        cond: ValueId,
        /// Target block when `cond` is true.
        then_target: BlockId,
        /// Arguments passed to `then_target`.
        then_args: Vec<ValueId>,
        /// Target block when `cond` is false.
        else_target: BlockId,
        /// Arguments passed to `else_target`.
        else_args: Vec<ValueId>,
    },
    /// Multi-way branch on an unboxed `Repr::Int32` discriminant.
    Switch {
        /// Discriminant value (`Repr::Int32`).
        discr: ValueId,
        /// Constant case edges `(case_value, target, args)`.
        cases: Vec<(i32, BlockId, Vec<ValueId>)>,
        /// Fallback target block when no case matches.
        default_target: BlockId,
        /// Arguments passed to `default_target`.
        default_args: Vec<ValueId>,
    },
    /// Returns a `Repr::Tagged` value from the function.
    Return(ValueId),
    /// Unconditional deoptimization exit back to T0/T1.
    Deopt {
        /// Frame state describing interpreter frame reconstruction.
        fs: FsId,
        /// Diagnostic reason for deopt counters.
        reason: DeoptReason,
    },
}
impl Terminator {
    /// Visits every outgoing CFG edge `(target, args)` of this terminator.
    pub fn visit_edges<'a>(&'a self, mut f: impl FnMut(BlockId, &'a [ValueId])) {
        match self {
            Self::Jump { target, args } => f(*target, args),
            Self::Branch {
                then_target,
                then_args,
                else_target,
                else_args,
                ..
            } => {
                f(*then_target, then_args);
                f(*else_target, else_args);
            }
            Self::Switch {
                cases,
                default_target,
                default_args,
                ..
            } => {
                for (_, t, a) in cases {
                    f(*t, a);
                }
                f(*default_target, default_args);
            }
            Self::Return(_) | Self::Deopt { .. } => {}
        }
    }
    /// Visits every SSA [`ValueId`] used by this terminator.
    pub fn visit_operands(&self, mut f: impl FnMut(ValueId)) {
        match self {
            Self::Branch { cond: v, .. } | Self::Switch { discr: v, .. } | Self::Return(v) => {
                f(*v);
            }
            Self::Jump { .. } | Self::Deopt { .. } => {}
        }
        self.visit_edges(|_, args| {
            for &v in args {
                f(v);
            }
        });
    }
}
/// Interpreter frame reconstruction state captured at a guard, call, or safepoint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FrameState {
    /// Function (possibly inlined) described by this state.
    pub function: FunctionRef,
    /// Bytecode offset at which T0/T1 should resume.
    pub bytecode_offset: u32,
    /// Caller's frame state when this frame belongs to an inlined callee.
    pub outer: Option<FsId>,
    /// Value of `this` in the reconstructed frame.
    pub this: FsValue,
    /// Formal/actual argument values.
    pub args: Vec<FsValue>,
    /// Virtual register file values.
    pub registers: Vec<FsValue>,
    /// Lexical environment / closure context value.
    pub context: FsValue,
    /// Destination register for lazy deoptimization after a call returns.
    pub after_call: Option<Reg>,
}
impl FrameState {
    /// Visits every [`FsValue`] referenced directly by this frame state.
    pub fn visit_values(&self, mut f: impl FnMut(FsValue)) {
        f(self.this);
        f(self.context);
        for &v in self.args.iter().chain(&self.registers) {
            f(v);
        }
    }
}
/// Description of an escape-analyzed allocation to materialize on deoptimization.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VirtualObject {
    /// Shape of the heap object to allocate during deoptimization.
    pub shape: HeapRef,
    /// Total object size in machine words.
    pub words: u16,
    /// Byte offset of each tracked fixed field in `fields` (parallel to `fields`).
    pub field_offsets: Vec<u32>,
    /// Field values written into the materialized object's slots in order.
    pub fields: Vec<FsValue>,
    /// Optional pre-existing heap object to reuse instead of allocating when non-`undefined`
    /// (preserves JS identity for loop-carried SRA on iteration 0 before the first allocation).
    pub existing: Option<FsValue>,
}
impl VirtualObject {
    /// Visits every [`FsValue`] referenced directly by this virtual allocation (`existing` first).
    pub fn visit_values(&self, mut f: impl FnMut(FsValue)) {
        if let Some(ex) = self.existing {
            f(ex);
        }
        for &v in &self.fields {
            f(v);
        }
    }
}
