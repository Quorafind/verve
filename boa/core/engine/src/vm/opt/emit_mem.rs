//! T2 MIR lowering for property ICs, prototype loads, dense & typed arrays, lexical bindings,
//! `this`, `Math.*` intrinsics, and direct self-recursive calls (JIT v2 J7-2b1).

#![cfg_attr(not(test), forbid(clippy::unwrap_used))]

use boa_heap::{CellPtr, RawValue, ValueTag, cell_ptr_from_raw_value};
use boa_jit_abi::{
    CONTEXT_SLOTS_OFFSET, ELEMENTS_CAPACITY_OFFSET, ElementsKind, FeedbackIcState,
    INOBJECT_SLOTS_OFFSET, InstanceType, OBJECT_ELEMENTS_OFFSET, OBJECT_SLOTS_OFFSET, RuntimeFn,
    SLOT_ARRAY_DATA_OFFSET, SLOT_ARRAY_USED_OFFSET, call_state,
};

// Compile-time check that `boa_mir`'s `STRING_LENGTH_OFFSET` (40) matches `JsStringVTable::len`.
const _: () = assert!(boa_string::JS_STRING_LEN_OFFSET == 40);
use boa_mir::{
    CallTarget, ConstVal, DeoptReason, FieldKind, HeapRef, IntCmp, IntrinsicOp, OnOverflow, Op,
    ProtectorId, Repr, Terminator, TypeSet, TypedArrayKind as MirTypedKind, ValueId,
};
use boa_string::JsString;
use rustc_hash::FxHashMap;

use crate::Context;
use crate::builtins::{Array, RegExp};
use crate::heap::TracedValue;
use crate::native_function::{NativeFunctionObject, NativeFunctionPointer};
use crate::object::cell::{
    cell_get_inobject_raw, cell_header, cell_is_function, cell_shape_ptr, cell_try_downcast_ref,
};
use crate::object::dictionary::{NAME_DICT_VERSION_OFFSET, NameDictionary};
use crate::object::protectors::ProtectorKind;
use crate::object::shape::ShapeView;
use crate::object::shape::v2::ShapeCell;
use crate::object::slots::SlotArray;
use crate::property::PropertyKey;
use crate::vm::cache_ir::{CacheIrStub, FastStub, IcKind};
use crate::vm::feedback::FeedbackVector;
use crate::vm::opcode::{IndexOperand, Instruction, RegisterOperand};
use crate::vm::{CodeBlock, Constant};
use boa_ast::scope::BindingLocatorScope;

use super::graph::{BuildFailure, DecodedInst, GraphCtx, InlineFrame};
use super::inline::{
    CtorSnap, InlineCallee, InlineOutcome, snapshot_inline_callee, snapshot_inline_ctor,
};

/// Parameter index reserved in `args_buf` for the single captured `ContextCell` pointer.
pub(crate) const ENV_PARAM_IDX: u16 = 14;
/// Parameter index reserved in `args_buf` for cached `this`.
pub(crate) const THIS_PARAM_IDX: u16 = 15;
/// Total `u64` entries in the stack argument buffer passed to `T2EntryFn`.
pub(crate) const ARGS_BUF_LEN: usize = 16;

/// Constant-pool table mapping live heap `CellPtr`s to deduplicated MIR [`HeapRef`]s.
#[derive(Default)]
pub(crate) struct HeapConstPool {
    cells: Vec<CellPtr>,
    map: FxHashMap<usize, HeapRef>,
}

impl HeapConstPool {
    pub(crate) fn intern(&mut self, cell: CellPtr) -> HeapRef {
        if let Some(&href) = self.map.get(&cell.addr()) {
            return href;
        }
        #[allow(clippy::cast_possible_truncation)]
        let href = HeapRef::new(self.cells.len() as u32);
        self.cells.push(cell);
        self.map.insert(cell.addr(), href);
        href
    }

    pub(crate) fn resolve(&self, href: HeapRef) -> Option<CellPtr> {
        self.cells.get(href.index()).copied()
    }
}

#[derive(Clone, Copy)]
pub(crate) enum MathIntrinsic {
    Abs,
    Sqrt,
    Floor,
    Ceil,
    Trunc,
    Imul,
    Clz32,
}

#[derive(Clone, Copy)]
pub(crate) enum MonoIc {
    Uninitialized,
    Unsupported,
    OwnFixedLoad {
        shape: CellPtr,
        slot_index: u32,
    },
    OwnDynamicLoad {
        shape: CellPtr,
        dynamic_index: u32,
    },
    ProtoLoad {
        shape: CellPtr,
        validity: CellPtr,
        holder: CellPtr,
        slot_index: u32,
        in_object: bool,
    },
    OwnFixedStore {
        shape: CellPtr,
        slot_index: u32,
    },
    OwnDynamicStore {
        shape: CellPtr,
        dynamic_index: u32,
    },
    ArrayLength,
    StringLength,
    TypedArrayLength(MirTypedKind),
    DenseElementLoad,
    DenseElementStore,
    TypedElementLoad(MirTypedKind),
    TypedElementStore(MirTypedKind),
}

impl MonoIc {
    const fn shape_cell(self) -> Option<CellPtr> {
        match self {
            Self::OwnFixedLoad { shape, .. }
            | Self::OwnDynamicLoad { shape, .. }
            | Self::ProtoLoad { shape, .. }
            | Self::OwnFixedStore { shape, .. }
            | Self::OwnDynamicStore { shape, .. } => Some(shape),
            _ => None,
        }
    }
}

/// Snapshot of a property/element IC site: monomorphic or 2–4 shape polymorphic dispatch chain.
#[derive(Clone)]
pub(crate) enum IcPlan {
    Mono(MonoIc),
    Poly(Vec<MonoIc>),
}

/// Maximum number of distinct shapes inlined in a T2 polymorphic IC chain.
const MAX_POLY_SHAPES: usize = 4;

#[derive(Clone, Copy)]
pub(crate) enum GlobalConstVal {
    Raw(RawValue),
    Object(CellPtr),
}

#[derive(Clone, Copy)]
pub(crate) enum BindingMeta {
    GlobalDeclarative(u32),
    GlobalConst {
        val: GlobalConstVal,
        validity: CellPtr,
    },
    StackDeclarative {
        env_idx: u32,
        slot_idx: u32,
    },
    Other,
}

#[derive(Clone, Copy)]
pub(crate) struct DictSlot {
    pub(crate) shape: CellPtr,
    pub(crate) dict: CellPtr,
    pub(crate) version: u32,
    pub(crate) value_offset: u32,
}

/// Pre-validated `(ShapeCell, instance_words)` pair for inline ordinary object allocation.
pub(crate) type AllocShape = (CellPtr, u16);

/// Compile-time snapshot of live feedback, realm objects, and binding metadata (zero GC).
pub(crate) struct OptSnapshot {
    pub(crate) fb_bits: Vec<u8>,
    pub(crate) ic_entries: Vec<IcPlan>,
    pub(crate) call_entries: Vec<(u8, Option<CellPtr>)>,
    pub(crate) global_object: CellPtr,
    pub(crate) global_dict_slots: Vec<Option<DictSlot>>,
    pub(crate) math_dict_slots: Vec<Option<DictSlot>>,
    pub(crate) regexp_shape: CellPtr,
    pub(crate) regexp_proto: CellPtr,
    pub(crate) regexp_proto_dict_slots: Vec<Option<DictSlot>>,
    pub(crate) array_shapes: Vec<CellPtr>,
    pub(crate) array_proto: CellPtr,
    pub(crate) array_proto_dict_slots: Vec<Option<DictSlot>>,
    pub(crate) global_env_len: Option<usize>,
    pub(crate) self_fn: Option<CellPtr>,
    pub(crate) math_fns: Vec<(MathIntrinsic, CellPtr)>,
    pub(crate) array_push_fn: Option<CellPtr>,
    pub(crate) array_pop_fn: Option<CellPtr>,
    pub(crate) regexp_exec_fn: Option<CellPtr>,
    pub(crate) bindings: Vec<BindingMeta>,
    pub(crate) string_literals: Vec<Option<JsString>>,
    pub(crate) empty_obj_shape: Option<AllocShape>,
    pub(crate) object_literal_shapes: Vec<Option<AllocShape>>,
    pub(crate) empty_array_shape: Option<CellPtr>,
    pub(crate) array_literals: Vec<Option<(CellPtr, CellPtr, u32)>>,
    pub(crate) inline_callees: FxHashMap<usize, InlineCallee>,
    pub(crate) inline_ctors: FxHashMap<usize, CtorSnap>,
}

impl OptSnapshot {
    pub(crate) fn capture(
        context: &Context,
        code: &CodeBlock,
        fb_cell: Option<CellPtr>,
        warm_for_cold_deopt: bool,
    ) -> Self {
        Self::capture_with_depth(context, code, fb_cell, 0, warm_for_cold_deopt)
    }

    pub(crate) fn capture_with_depth(
        context: &Context,
        code: &CodeBlock,
        fb_cell: Option<CellPtr>,
        depth: u8,
        warm_for_cold_deopt: bool,
    ) -> Self {
        let mut fb_bits = Vec::new();
        let mut ic_entries = Vec::new();
        let mut call_entries = Vec::new();
        if let Some(fb) = fb_cell {
            let slots = FeedbackVector::slots(fb);
            fb_bits.reserve(slots.len());
            ic_entries.reserve(slots.len());
            call_entries.reserve(slots.len());
            for (idx, s) in slots.iter().enumerate() {
                fb_bits.push(s.bits.get());
                #[allow(clippy::cast_possible_truncation)]
                let slot_u32 = idx as u32;
                ic_entries.push(snapshot_ic_slot(fb, slot_u32));
                let (cstate, ctarget, _) = FeedbackVector::call_feedback(fb, slot_u32);
                call_entries.push((cstate, ctarget));
            }
        }
        let self_fn = (depth == 0)
            .then(|| {
                context
                    .vm
                    .frames
                    .last()
                    .filter(|f| f.function_index() < context.vm.stack.len())
                    .and_then(|f| context.vm.stack.get_function(f))
                    .map(|o| o.cell_ptr())
            })
            .flatten();
        let bindings = snapshot_bindings(context, code);
        let global_object = context.global_object().cell_ptr();
        let (global_dict_slots, global_env_len) =
            snapshot_global_dict_slots(context, code, global_object);
        let math_cell = context.intrinsics().objects().math().cell_ptr();
        let math_dict_slots = snapshot_dict_slots(code, math_cell);
        let regexp_shape = context.intrinsics().templates().regexp().shape().cell_ptr();
        let regexp_proto = context
            .intrinsics()
            .constructors()
            .regexp()
            .prototype()
            .cell_ptr();
        let regexp_proto_dict_slots = snapshot_proto_dict_slots(code, regexp_shape, regexp_proto);
        let array_base_shape = context.intrinsics().templates().array().shape().cell_ptr();
        let array_proto = context
            .intrinsics()
            .constructors()
            .array()
            .prototype()
            .cell_ptr();
        let (array_shapes, array_proto_dict_slots) =
            snapshot_array_proto_dict_slots(code, array_base_shape, array_proto);
        let inline_callees = snapshot_inline_callees(
            context,
            &call_entries,
            &ic_entries,
            self_fn,
            global_object,
            depth,
            warm_for_cold_deopt,
        );
        let inline_ctors = snapshot_inline_ctors(
            context,
            &call_entries,
            self_fn,
            global_object,
            depth,
            warm_for_cold_deopt,
        );
        let (empty_obj_shape, object_literal_shapes) = snapshot_object_shapes(context, code);
        let (empty_array_shape, array_literals) =
            snapshot_array_shapes(array_base_shape, array_proto, code);
        let string_literals = snapshot_string_literals(code);
        let array_proto_obj = context.intrinsics().constructors().array().prototype();
        let regexp_proto_obj = context.intrinsics().constructors().regexp().prototype();
        let array_push_fn = snapshot_builtin_method(&array_proto_obj, "push", Array::push);
        let array_pop_fn = snapshot_builtin_method(&array_proto_obj, "pop", Array::pop);
        let regexp_exec_fn = snapshot_builtin_method(&regexp_proto_obj, "exec", RegExp::exec);
        Self {
            fb_bits,
            ic_entries,
            call_entries,
            global_object,
            global_dict_slots,
            math_dict_slots,
            regexp_shape,
            regexp_proto,
            regexp_proto_dict_slots,
            array_shapes,
            array_proto,
            array_proto_dict_slots,
            global_env_len,
            self_fn,
            math_fns: snapshot_math_fns(context),
            array_push_fn,
            array_pop_fn,
            regexp_exec_fn,
            bindings,
            string_literals,
            empty_obj_shape,
            object_literal_shapes,
            empty_array_shape,
            array_literals,
            inline_callees,
            inline_ctors,
        }
    }
}

fn snapshot_bindings(context: &Context, code: &CodeBlock) -> Vec<BindingMeta> {
    let env = context.vm.frame().realm.environment();
    let global_env = (!env.poisoned()).then(|| env.kind().as_global()).flatten();
    code.bindings
        .iter()
        .map(|b| match b.scope() {
            BindingLocatorScope::GlobalDeclarative => {
                let idx = b.binding_index();
                if let Some((raw, validity)) = global_env.and_then(|g| g.const_slot_snapshot(idx))
                    && let Some(val) = global_const_val_from_raw(raw)
                {
                    return BindingMeta::GlobalConst { val, validity };
                }
                BindingMeta::GlobalDeclarative(idx)
            }
            BindingLocatorScope::Stack(env_idx) => BindingMeta::StackDeclarative {
                env_idx,
                slot_idx: b.binding_index(),
            },
            BindingLocatorScope::GlobalObject => BindingMeta::Other,
        })
        .collect()
}

fn global_const_val_from_raw(raw: RawValue) -> Option<GlobalConstVal> {
    match raw.tag() {
        ValueTag::Int32
        | ValueTag::Float64
        | ValueTag::Bool
        | ValueTag::Null
        | ValueTag::Undefined => Some(GlobalConstVal::Raw(raw)),
        ValueTag::Object => cell_ptr_from_raw_value(raw).map(GlobalConstVal::Object),
        _ => None,
    }
}

fn raw_const_type_set(raw: RawValue) -> TypeSet {
    match raw.tag() {
        ValueTag::Int32 => TypeSet::INT32,
        ValueTag::Float64 => TypeSet::DOUBLE,
        ValueTag::Bool => TypeSet::BOOL,
        ValueTag::Null => TypeSet::NULL,
        ValueTag::Undefined => TypeSet::UNDEFINED,
        _ => TypeSet::ANY_JS,
    }
}

/// Reads the live JS function `CellPtr` stored at a `ProtoLoad` holder slot without touching RC or GC.
pub(super) fn read_proto_load_fn(
    holder: CellPtr,
    slot_index: u32,
    in_object: bool,
) -> Option<CellPtr> {
    let raw = if in_object {
        cell_get_inobject_raw(holder, slot_index as usize)?
    } else {
        let slots_arr = SlotArray::from_raw_value(cell_header(holder).slots.get())?;
        if slot_index >= slots_arr.used() {
            return None;
        }
        RawValue::from_bits(slots_arr.get(slot_index).to_bits())
    };
    let cell = cell_ptr_from_raw_value(raw)?;
    cell_is_function(cell).then_some(cell)
}

fn snapshot_inline_callees(
    context: &Context,
    call_entries: &[(u8, Option<CellPtr>)],
    ic_entries: &[IcPlan],
    self_fn: Option<CellPtr>,
    global_object: CellPtr,
    depth: u8,
    warm_for_cold_deopt: bool,
) -> FxHashMap<usize, InlineCallee> {
    let mut map = FxHashMap::default();
    let mut try_add = |target: CellPtr| {
        if self_fn == Some(target) || map.contains_key(&target.addr()) {
            return;
        }
        if let Some(callee) =
            snapshot_inline_callee(context, target, global_object, depth, warm_for_cold_deopt)
        {
            map.insert(target.addr(), callee);
        }
    };
    for &(cstate, ctarget) in call_entries {
        if cstate == call_state::MONOMORPHIC_FN
            && let Some(target) = ctarget
        {
            try_add(target);
        }
    }
    for plan in ic_entries {
        match plan {
            IcPlan::Mono(MonoIc::ProtoLoad {
                holder,
                slot_index,
                in_object,
                ..
            }) => {
                if let Some(fn_cell) = read_proto_load_fn(*holder, *slot_index, *in_object) {
                    try_add(fn_cell);
                }
            }
            IcPlan::Poly(entries) => {
                for entry in entries {
                    if let MonoIc::ProtoLoad {
                        holder,
                        slot_index,
                        in_object,
                        ..
                    } = *entry
                        && let Some(fn_cell) = read_proto_load_fn(holder, slot_index, in_object)
                    {
                        try_add(fn_cell);
                    }
                }
            }
            IcPlan::Mono(_) => {}
        }
    }
    map
}

fn snapshot_inline_ctors(
    context: &Context,
    call_entries: &[(u8, Option<CellPtr>)],
    self_fn: Option<CellPtr>,
    global_object: CellPtr,
    depth: u8,
    warm_for_cold_deopt: bool,
) -> FxHashMap<usize, CtorSnap> {
    let mut map = FxHashMap::default();
    for &(cstate, ctarget) in call_entries {
        if cstate != call_state::MONOMORPHIC_FN {
            continue;
        }
        let Some(target) = ctarget else {
            continue;
        };
        if self_fn == Some(target) || map.contains_key(&target.addr()) {
            continue;
        }
        let snap = snapshot_inline_ctor(context, target, global_object, depth, warm_for_cold_deopt);
        if !matches!(snap, CtorSnap::Unsupported) {
            map.insert(target.addr(), snap);
        }
    }
    map
}

fn snapshot_ordinary_shape(shape: CellPtr) -> Option<AllocShape> {
    // SAFETY: `shape` is a live `ShapeCell` under no-GC.
    let sc = unsafe { ShapeCell::from_cell(shape) };
    let words = sc.instance_words.get();
    (sc.is_ordinary_kind() && !sc.is_dictionary() && !sc.is_exclusive() && words >= 4)
        .then_some((shape, words))
}

fn snapshot_object_shapes(
    context: &Context,
    code: &CodeBlock,
) -> (Option<AllocShape>, Vec<Option<AllocShape>>) {
    let empty_shape = snapshot_ordinary_shape(
        context
            .intrinsics()
            .templates()
            .ordinary_object()
            .shape()
            .cell_ptr(),
    );
    let obj_proto = context
        .intrinsics()
        .constructors()
        .object()
        .prototype()
        .cell_ptr();
    let literal_shapes = code
        .object_literals
        .iter()
        .map(|lit| {
            lit.cached_shape
                .get(obj_proto)
                .and_then(snapshot_ordinary_shape)
        })
        .collect();
    (empty_shape, literal_shapes)
}

fn snapshot_array_shape_valid(shape: CellPtr) -> Option<CellPtr> {
    // SAFETY: `shape` is a live `ShapeCell` under no-GC.
    let sc = unsafe { ShapeCell::from_cell(shape) };
    (sc.instance_type == InstanceType::Array
        && !sc.is_dictionary()
        && !sc.is_exclusive()
        && sc.instance_words.get() == 5)
        .then_some(shape)
}

type ArrayShapesSnapshot = (Option<CellPtr>, Vec<Option<(CellPtr, CellPtr, u32)>>);

fn snapshot_array_shapes(
    array_base_shape: CellPtr,
    array_proto: CellPtr,
    code: &CodeBlock,
) -> ArrayShapesSnapshot {
    let empty_shape = snapshot_array_shape_valid(array_base_shape);
    let literals = code
        .array_literals
        .iter()
        .map(|lit| {
            let shape = lit
                .cached_shape
                .get(array_proto)
                .and_then(snapshot_array_shape_valid)?;
            let tpl = lit.elements_template.get()?;
            let len = u32::try_from(lit.elements.len()).ok()?;
            Some((shape, tpl, len))
        })
        .collect();
    (empty_shape, literals)
}

fn snapshot_string_literals(code: &CodeBlock) -> Vec<Option<JsString>> {
    code.constants
        .iter()
        .map(|c| match c {
            Constant::String(s) => Some(s.clone()),
            _ => None,
        })
        .collect()
}

fn snapshot_builtin_method(
    proto: &crate::object::JsObject,
    name: &str,
    expected: NativeFunctionPointer,
) -> Option<CellPtr> {
    let key = PropertyKey::String(JsString::from(name));
    let desc = proto.borrow().properties().get(&key)?;
    let obj = desc.value()?.as_object()?;
    let cell = obj.cell_ptr();
    let matches = cell_try_downcast_ref::<NativeFunctionObject>(cell)
        .and_then(|nf| nf.f.as_fn_ptr())
        .is_some_and(|fp| core::ptr::fn_addr_eq(fp, expected));
    matches.then_some(cell)
}

fn snapshot_dict_slots(code: &CodeBlock, obj_cell: CellPtr) -> Vec<Option<DictSlot>> {
    let shape = cell_shape_ptr(obj_cell);
    if !ShapeView::from_cell(shape).is_unique() {
        return Vec::new();
    }
    let Some(dict) = cell_header(obj_cell).slots_ptr() else {
        return Vec::new();
    };
    code.ic
        .iter()
        .map(|name| {
            let key = PropertyKey::String(name.clone());
            let (version, value_offset) =
                NameDictionary::from_cell(dict).jit_data_slot_layout(&key)?;
            Some(DictSlot {
                shape,
                dict,
                version,
                value_offset,
            })
        })
        .collect()
}

/// Snapshots dictionary-mode data properties inherited directly from `proto_cell` by instances
/// with `instance_shape`, excluding any property shadowed as an own property on `instance_shape`.
fn snapshot_proto_dict_slots(
    code: &CodeBlock,
    instance_shape: CellPtr,
    proto_cell: CellPtr,
) -> Vec<Option<DictSlot>> {
    let inst_view = ShapeView::from_cell(instance_shape);
    if inst_view.is_unique() || inst_view.prototype_ptr() != Some(proto_cell) {
        return Vec::new();
    }
    let proto_shape = cell_shape_ptr(proto_cell);
    if !ShapeView::from_cell(proto_shape).is_unique() {
        return Vec::new();
    }
    let Some(dict) = cell_header(proto_cell).slots_ptr() else {
        return Vec::new();
    };
    code.ic
        .iter()
        .map(|name| {
            let key = PropertyKey::String(name.clone());
            if inst_view.lookup(&key).is_some() {
                return None;
            }
            let (version, value_offset) =
                NameDictionary::from_cell(dict).jit_data_slot_layout(&key)?;
            Some(DictSlot {
                shape: proto_shape,
                dict,
                version,
                value_offset,
            })
        })
        .collect()
}

/// Snapshots dictionary-mode data properties inherited from `Array.prototype` across all
/// zero-own-property dense/empty `Array` transition shapes reachable from `array_base_shape`.
fn snapshot_array_proto_dict_slots(
    code: &CodeBlock,
    array_base_shape: CellPtr,
    array_proto: CellPtr,
) -> (Vec<CellPtr>, Vec<Option<DictSlot>>) {
    const KINDS: [ElementsKind; 6] = [
        ElementsKind::PackedInt32,
        ElementsKind::PackedNumber,
        ElementsKind::PackedAny,
        ElementsKind::HoleyInt32,
        ElementsKind::HoleyNumber,
        ElementsKind::HoleyAny,
    ];
    let base_view = ShapeView::from_cell(array_base_shape);
    if base_view.is_unique()
        || base_view.property_count() != 0
        || base_view.prototype_ptr() != Some(array_proto)
    {
        return (Vec::new(), Vec::new());
    }
    let proto_shape = cell_shape_ptr(array_proto);
    if !ShapeView::from_cell(proto_shape).is_unique() {
        return (Vec::new(), Vec::new());
    }
    let Some(dict) = cell_header(array_proto).slots_ptr() else {
        return (Vec::new(), Vec::new());
    };
    let mut shapes = vec![array_base_shape];
    let mut idx = 0usize;
    while idx < shapes.len() && shapes.len() < 8 {
        let cur = shapes[idx];
        idx += 1;
        // SAFETY: `cur` is a live `ShapeCell` reachable from the realm's array template under no-GC.
        let sc = unsafe { ShapeCell::from_cell(cur) };
        for kind in KINDS {
            if let Some(child) = sc.lookup_elements_kind_transition(kind)
                && !shapes.contains(&child)
            {
                let cv = ShapeView::from_cell(child);
                if !cv.is_unique()
                    && cv.property_count() == 0
                    && cv.prototype_ptr() == Some(array_proto)
                {
                    shapes.push(child);
                }
            }
        }
    }
    let slots = code
        .ic
        .iter()
        .map(|name| {
            let key = PropertyKey::String(name.clone());
            let (version, value_offset) =
                NameDictionary::from_cell(dict).jit_data_slot_layout(&key)?;
            Some(DictSlot {
                shape: proto_shape,
                dict,
                version,
                value_offset,
            })
        })
        .collect();
    (shapes, slots)
}

fn snapshot_global_dict_slots(
    context: &Context,
    code: &CodeBlock,
    global_cell: CellPtr,
) -> (Vec<Option<DictSlot>>, Option<usize>) {
    let env = context.vm.frame().realm.environment();
    if env.poisoned() {
        return (Vec::new(), None);
    }
    let env_len = env.kind().as_global().map(|g| g.bindings().borrow().len());
    (snapshot_dict_slots(code, global_cell), env_len)
}

fn snapshot_math_fns(context: &Context) -> Vec<(MathIntrinsic, CellPtr)> {
    let math = context.intrinsics().objects().math();
    let specs = [
        ("abs", MathIntrinsic::Abs),
        ("sqrt", MathIntrinsic::Sqrt),
        ("floor", MathIntrinsic::Floor),
        ("ceil", MathIntrinsic::Ceil),
        ("trunc", MathIntrinsic::Trunc),
        ("imul", MathIntrinsic::Imul),
        ("clz32", MathIntrinsic::Clz32),
    ];
    let mut out = Vec::with_capacity(specs.len());
    for (name, kind) in specs {
        let key = PropertyKey::String(JsString::from(name));
        if let Some(desc) = math.borrow().properties().get(&key)
            && let Some(val) = desc.value()
            && let Some(obj) = val.as_object()
        {
            out.push((kind, obj.cell_ptr()));
        }
    }
    out
}

fn snapshot_ic_slot(fb: CellPtr, slot: u32) -> IcPlan {
    let state = FeedbackVector::ic_state(fb, slot);
    if state == FeedbackIcState::Uninitialized {
        return IcPlan::Mono(MonoIc::Uninitialized);
    }
    let Some(mut cur_opt) = FeedbackVector::ic_stub_head(fb, slot) else {
        return IcPlan::Mono(MonoIc::Uninitialized);
    };
    if state == FeedbackIcState::Monomorphic {
        // SAFETY: `cur_opt` is a live `ManagedCell<CacheIrStub>` linked from `fb`.
        let stub = unsafe { CacheIrStub::from_cell(cur_opt) };
        if stub.next.get().is_some() || stub.is_stale() {
            return IcPlan::Mono(MonoIc::Unsupported);
        }
        return IcPlan::Mono(classify_stub(stub));
    }
    if state != FeedbackIcState::Polymorphic {
        return IcPlan::Mono(MonoIc::Unsupported);
    }
    let mut entries: Vec<MonoIc> = Vec::with_capacity(MAX_POLY_SHAPES);
    let mut steps = 0usize;
    loop {
        steps += 1;
        if steps > MAX_POLY_SHAPES * 2 {
            return IcPlan::Mono(MonoIc::Unsupported);
        }
        // SAFETY: `cur_opt` is a live `ManagedCell<CacheIrStub>` linked from `fb`.
        let stub = unsafe { CacheIrStub::from_cell(cur_opt) };
        let next = stub.next.get();
        if !stub.is_stale() {
            let classified = classify_stub(stub);
            let Some(shape) = classified.shape_cell() else {
                return IcPlan::Mono(MonoIc::Unsupported);
            };
            if !entries.iter().any(|e| e.shape_cell() == Some(shape)) {
                if entries.len() >= MAX_POLY_SHAPES {
                    return IcPlan::Mono(MonoIc::Unsupported);
                }
                entries.push(classified);
            }
        }
        let Some(next_cell) = next else {
            break;
        };
        cur_opt = next_cell;
    }
    match entries.len() {
        0 => IcPlan::Mono(MonoIc::Uninitialized),
        1 => IcPlan::Mono(entries[0]),
        _ => IcPlan::Poly(entries),
    }
}

fn classify_stub(stub: &CacheIrStub) -> MonoIc {
    let cell_at = |i: u16| {
        stub.fields
            .get(usize::from(i))
            .and_then(crate::vm::cache_ir::StubFieldEntry::as_cell)
    };
    match stub.fast {
        FastStub::OwnFixedLoad {
            shape_field,
            slot_index,
        } => cell_at(shape_field).map_or(MonoIc::Unsupported, |shape| MonoIc::OwnFixedLoad {
            shape,
            slot_index,
        }),
        FastStub::OwnDynamicLoad {
            shape_field,
            dynamic_index,
        } => cell_at(shape_field).map_or(MonoIc::Unsupported, |shape| MonoIc::OwnDynamicLoad {
            shape,
            dynamic_index,
        }),
        FastStub::ProtoLoad {
            shape_field,
            validity_field,
            holder_field,
            slot_index,
            in_object,
        } => match (
            cell_at(shape_field),
            cell_at(validity_field),
            cell_at(holder_field),
        ) {
            (Some(shape), Some(validity), Some(holder)) => MonoIc::ProtoLoad {
                shape,
                validity,
                holder,
                slot_index,
                in_object,
            },
            _ => MonoIc::Unsupported,
        },
        FastStub::OwnFixedStore {
            shape_field,
            slot_index,
        } => cell_at(shape_field).map_or(MonoIc::Unsupported, |shape| MonoIc::OwnFixedStore {
            shape,
            slot_index,
        }),
        FastStub::OwnDynamicStore {
            shape_field,
            dynamic_index,
        } => cell_at(shape_field).map_or(MonoIc::Unsupported, |shape| MonoIc::OwnDynamicStore {
            shape,
            dynamic_index,
        }),
        FastStub::ArrayLength => MonoIc::ArrayLength,
        FastStub::StringLength => MonoIc::StringLength,
        FastStub::DenseElementLoad => MonoIc::DenseElementLoad,
        FastStub::DenseElementStore => MonoIc::DenseElementStore,
        FastStub::TypedElementLoad | FastStub::TypedElementStore | FastStub::None => {
            classify_typed_stub(stub)
        }
    }
}

fn classify_typed_stub(stub: &CacheIrStub) -> MonoIc {
    let Some(kind) = decode_typed_kind(stub.typed_kind) else {
        return MonoIc::Unsupported;
    };
    match stub.kind {
        IcKind::GetNamed => MonoIc::TypedArrayLength(kind),
        IcKind::GetKeyed => MonoIc::TypedElementLoad(kind),
        IcKind::SetKeyed => MonoIc::TypedElementStore(kind),
        _ => MonoIc::Unsupported,
    }
}

const fn decode_typed_kind(tag: u8) -> Option<MirTypedKind> {
    Some(match tag {
        0 => MirTypedKind::Int8,
        1 => MirTypedKind::Uint8,
        2 => MirTypedKind::Uint8Clamped,
        3 => MirTypedKind::Int16,
        4 => MirTypedKind::Uint16,
        5 => MirTypedKind::Int32,
        6 => MirTypedKind::Uint32,
        10 => MirTypedKind::Float32,
        11 => MirTypedKind::Float64,
        _ => return None,
    })
}

#[inline]
const fn u32_off(v: usize) -> u32 {
    #[allow(clippy::cast_possible_truncation)]
    {
        v as u32
    }
}

impl GraphCtx {
    pub(super) fn emit_this_load(&mut self, dst: RegisterOperand) {
        if self.inline_frame.is_none() {
            self.uses_this = true;
        }
        self.set_reg(dst, self.this_param, TypeSet::ANY_JS);
    }

    pub(super) fn emit_get_name(
        &mut self,
        dst: RegisterOperand,
        binding_index: IndexOperand,
        pc: u32,
    ) -> Result<(), BuildFailure> {
        self.uses_env_chain = true;
        let fs = self.frame_state(pc).ok_or(BuildFailure::Unsupported)?;
        let meta = self
            .snap
            .bindings
            .get(usize::from(binding_index))
            .copied()
            .unwrap_or(BindingMeta::Other);
        match meta {
            BindingMeta::GlobalConst { val, validity } => {
                let v_ref = self.consts.intern(validity);
                self.b.emit_void(Op::GuardValidity(v_ref), Some(fs));
                let (v, ty) = match val {
                    GlobalConstVal::Raw(raw) => {
                        (self.c_val(ConstVal::Raw(raw)), raw_const_type_set(raw))
                    }
                    GlobalConstVal::Object(cell) => {
                        let href = self.consts.intern(cell);
                        (self.c_val(ConstVal::Heap(href)), TypeSet::OBJECT)
                    }
                };
                self.set_reg(dst, v, ty);
                Ok(())
            }
            BindingMeta::GlobalDeclarative(slot_idx) => {
                let idx_i32 = i32::try_from(slot_idx).map_err(|_| BuildFailure::Unsupported)?;
                let idx_raw = self.c_val(ConstVal::Raw(RawValue::from_i32(idx_i32)));
                let val = self.b.emit_val(
                    Op::CallRuntime(RuntimeFn::GetNamedGeneric, vec![idx_raw]),
                    Some(fs),
                );
                self.b.emit_void(Op::GuardNotHole(val), Some(fs));
                self.set_reg(dst, val, TypeSet::ANY_JS);
                Ok(())
            }
            BindingMeta::StackDeclarative { env_idx, slot_idx } => {
                if self.inline_frame.is_none() {
                    if let Some(prev) = self.env_stack_idx
                        && prev != env_idx
                    {
                        return Err(BuildFailure::Unsupported);
                    }
                    self.env_stack_idx = Some(env_idx);
                }
                let byte_off = u32_off(CONTEXT_SLOTS_OFFSET)
                    .checked_add(slot_idx.checked_mul(8).ok_or(BuildFailure::Unsupported)?)
                    .ok_or(BuildFailure::Unsupported)?;
                let val = self.b.emit_val(
                    Op::LoadField(self.env_param, FieldKind::Context, byte_off, Repr::Tagged),
                    None,
                );
                self.b.emit_void(Op::GuardNotHole(val), Some(fs));
                self.set_reg(dst, val, TypeSet::ANY_JS);
                Ok(())
            }
            BindingMeta::Other => Err(BuildFailure::Unsupported),
        }
    }

    pub(super) fn emit_get_name_global(
        &mut self,
        dst: RegisterOperand,
        binding_index: IndexOperand,
        ic_index: IndexOperand,
        slot: IndexOperand,
        pc: u32,
    ) -> Result<bool, BuildFailure> {
        self.uses_env_chain = true;
        let g_ref = self.consts.intern(self.snap.global_object);
        let obj = self.c_val(ConstVal::Heap(g_ref));
        if matches!(
            self.ic_plan(slot),
            IcPlan::Mono(
                MonoIc::OwnFixedLoad { .. }
                    | MonoIc::OwnDynamicLoad { .. }
                    | MonoIc::ProtoLoad { .. }
            ) | IcPlan::Poly(_)
        ) {
            return self.emit_get_named_from_val(dst, obj, slot, pc);
        }
        // Dictionary-mode global object fast path guarded by `(shape, dict_cell, version)` plus
        // entry check on unpoisoned global declarative environment length.
        let is_global_binding = matches!(
            self.snap.bindings.get(usize::from(binding_index)),
            Some(BindingMeta::Other)
        );
        let (Some(gslot), Some(env_len)) = (
            self.snap
                .global_dict_slots
                .get(usize::from(ic_index))
                .copied()
                .flatten(),
            self.snap.global_env_len,
        ) else {
            return self.emit_cold_unreached_or_needs_fb(pc);
        };
        if !is_global_binding {
            return Err(BuildFailure::Unsupported);
        }
        let fs = self.frame_state(pc).ok_or(BuildFailure::Unsupported)?;
        self.global_env_len = Some(env_len);
        let val = self.emit_dict_slot_load(obj, gslot, fs);
        self.set_reg(dst, val, TypeSet::ANY_JS);
        Ok(false)
    }

    fn emit_dict_slot_load(&mut self, obj: ValueId, dslot: DictSlot, fs: boa_mir::FsId) -> ValueId {
        let (sref, dref) = (
            self.consts.intern(dslot.shape),
            self.consts.intern(dslot.dict),
        );
        self.b.emit_void(Op::GuardShape(obj, sref), Some(fs));
        let dict = self.b.emit_val(
            Op::LoadField(
                obj,
                FieldKind::Fixed,
                u32_off(OBJECT_SLOTS_OFFSET),
                Repr::Tagged,
            ),
            None,
        );
        let exp_dict = self.c_val(ConstVal::Heap(dref));
        let same_dict = self.b.emit_val(Op::CmpTaggedIdentity(dict, exp_dict), None);
        self.emit_deopt_if_false(same_dict, fs, DeoptReason::ShapeMismatch);
        let ver = self.b.emit_val(
            Op::LoadField(
                dict,
                FieldKind::Fixed,
                u32_off(NAME_DICT_VERSION_OFFSET),
                Repr::Int32,
            ),
            None,
        );
        let exp_ver = self.c_i32(dslot.version.cast_signed());
        let ver_ok = self.b.emit_val(Op::CmpI32(IntCmp::Eq, ver, exp_ver), None);
        self.emit_deopt_if_false(ver_ok, fs, DeoptReason::ShapeMismatch);
        self.b.emit_val(
            Op::LoadField(dict, FieldKind::Fixed, dslot.value_offset, Repr::Tagged),
            None,
        )
    }

    pub(super) fn emit_get_named(
        &mut self,
        dst: RegisterOperand,
        value: RegisterOperand,
        ic_index: IndexOperand,
        slot: IndexOperand,
        pc: u32,
    ) -> Result<bool, BuildFailure> {
        let obj = self.reg_val(value);
        if matches!(self.ic_plan(slot), IcPlan::Mono(MonoIc::Uninitialized)) {
            if let Some(mslot) = self
                .snap
                .math_dict_slots
                .get(usize::from(ic_index))
                .copied()
                .flatten()
            {
                let fs = self.frame_state(pc).ok_or(BuildFailure::Unsupported)?;
                let val = self.emit_dict_slot_load(obj, mslot, fs);
                self.set_reg(dst, val, TypeSet::ANY_JS);
                return Ok(false);
            }
            if let Some(rslot) = self
                .snap
                .regexp_proto_dict_slots
                .get(usize::from(ic_index))
                .copied()
                .flatten()
            {
                let fs = self.frame_state(pc).ok_or(BuildFailure::Unsupported)?;
                let rx_sref = self.consts.intern(self.snap.regexp_shape);
                self.b.emit_void(Op::GuardShape(obj, rx_sref), Some(fs));
                let proto_ref = self.consts.intern(self.snap.regexp_proto);
                let proto_val = self.c_val(ConstVal::Heap(proto_ref));
                let val = self.emit_dict_slot_load(proto_val, rslot, fs);
                self.set_reg(dst, val, TypeSet::ANY_JS);
                return Ok(false);
            }
            if !self.snap.array_shapes.is_empty()
                && let Some(aslot) = self
                    .snap
                    .array_proto_dict_slots
                    .get(usize::from(ic_index))
                    .copied()
                    .flatten()
            {
                let fs = self.frame_state(pc).ok_or(BuildFailure::Unsupported)?;
                let shapes = self.snap.array_shapes.clone();
                let hit_bb = self.b.create_block();
                for shape in shapes {
                    let sref = self.consts.intern(shape);
                    let cond = self.b.emit_val(Op::TestShape(obj, sref), None);
                    let miss_bb = self.b.create_block();
                    self.b.terminate(Terminator::Branch {
                        cond,
                        then_target: hit_bb,
                        then_args: Vec::new(),
                        else_target: miss_bb,
                        else_args: Vec::new(),
                    });
                    self.b.switch_to_block(miss_bb);
                }
                self.b.terminate(Terminator::Deopt {
                    fs,
                    reason: DeoptReason::ShapeMismatch,
                });
                self.b.switch_to_block(hit_bb);
                let proto_ref = self.consts.intern(self.snap.array_proto);
                let proto_val = self.c_val(ConstVal::Heap(proto_ref));
                let val = self.emit_dict_slot_load(proto_val, aslot, fs);
                self.set_reg(dst, val, TypeSet::ANY_JS);
                return Ok(false);
            }
        }
        self.emit_get_named_from_val(dst, obj, slot, pc)
    }

    fn emit_get_named_from_val(
        &mut self,
        dst: RegisterOperand,
        obj: ValueId,
        slot: IndexOperand,
        pc: u32,
    ) -> Result<bool, BuildFailure> {
        let fs = self.frame_state(pc).ok_or(BuildFailure::Unsupported)?;
        match self.ic_plan(slot) {
            IcPlan::Mono(MonoIc::Uninitialized) => self.emit_cold_unreached_or_needs_fb(pc),
            IcPlan::Mono(MonoIc::OwnFixedLoad { shape, slot_index }) => {
                let sref = self.consts.intern(shape);
                self.b.emit_void(Op::GuardShape(obj, sref), Some(fs));
                let off = fixed_slot_off(slot_index)?;
                let v = self.b.emit_val(
                    Op::LoadField(obj, FieldKind::Fixed, off, Repr::Tagged),
                    None,
                );
                self.set_reg(dst, v, TypeSet::ANY_JS);
                Ok(false)
            }
            IcPlan::Mono(MonoIc::OwnDynamicLoad {
                shape,
                dynamic_index,
            }) => {
                let sref = self.consts.intern(shape);
                self.b.emit_void(Op::GuardShape(obj, sref), Some(fs));
                let v = self.emit_load_dynamic_slot(obj, dynamic_index, fs)?;
                self.set_reg(dst, v, TypeSet::ANY_JS);
                Ok(false)
            }
            IcPlan::Mono(MonoIc::ProtoLoad {
                shape,
                validity,
                holder,
                slot_index,
                in_object,
            }) => {
                let (sref, vref, href) = (
                    self.consts.intern(shape),
                    self.consts.intern(validity),
                    self.consts.intern(holder),
                );
                self.b.emit_void(Op::GuardShape(obj, sref), Some(fs));
                self.b.emit_void(Op::GuardValidity(vref), Some(fs));
                let hval = self.c_val(ConstVal::Heap(href));
                let v = if in_object {
                    let off = fixed_slot_off(slot_index)?;
                    self.b.emit_val(
                        Op::LoadField(hval, FieldKind::Fixed, off, Repr::Tagged),
                        None,
                    )
                } else {
                    self.emit_load_dynamic_slot(hval, slot_index, fs)?
                };
                self.set_reg(dst, v, TypeSet::ANY_JS);
                if let Some(fn_cell) = read_proto_load_fn(holder, slot_index, in_object)
                    && self.snap.inline_callees.contains_key(&fn_cell.addr())
                {
                    self.reg_known_fns[usize::from(dst)] = Some(vec![fn_cell]);
                }
                Ok(false)
            }
            IcPlan::Poly(entries) => {
                let mut poly_fns: Vec<CellPtr> = Vec::new();
                for entry in &entries {
                    if let MonoIc::ProtoLoad {
                        holder,
                        slot_index,
                        in_object,
                        ..
                    } = *entry
                        && let Some(fn_cell) = read_proto_load_fn(holder, slot_index, in_object)
                        && !poly_fns.contains(&fn_cell)
                    {
                        poly_fns.push(fn_cell);
                    }
                }
                let merge_bb = self.b.create_block();
                let res = self
                    .b
                    .add_block_param(merge_bb, Repr::Tagged, TypeSet::ANY_JS);
                for entry in entries {
                    let Some(shape) = entry.shape_cell() else {
                        return Err(BuildFailure::Unsupported);
                    };
                    let sref = self.consts.intern(shape);
                    let cond = self.b.emit_val(Op::TestShape(obj, sref), None);
                    let (hit_bb, miss_bb) = (self.b.create_block(), self.b.create_block());
                    self.b.terminate(Terminator::Branch {
                        cond,
                        then_target: hit_bb,
                        then_args: Vec::new(),
                        else_target: miss_bb,
                        else_args: Vec::new(),
                    });
                    self.b.switch_to_block(hit_bb);
                    let v = match entry {
                        MonoIc::OwnFixedLoad { slot_index, .. } => {
                            let off = fixed_slot_off(slot_index)?;
                            self.b.emit_val(
                                Op::LoadField(obj, FieldKind::Fixed, off, Repr::Tagged),
                                None,
                            )
                        }
                        MonoIc::OwnDynamicLoad { dynamic_index, .. } => {
                            self.emit_load_dynamic_slot(obj, dynamic_index, fs)?
                        }
                        MonoIc::ProtoLoad {
                            validity,
                            holder,
                            slot_index,
                            in_object,
                            ..
                        } => {
                            let (vref, href) =
                                (self.consts.intern(validity), self.consts.intern(holder));
                            self.b.emit_void(Op::GuardValidity(vref), Some(fs));
                            let hval = self.c_val(ConstVal::Heap(href));
                            if in_object {
                                let off = fixed_slot_off(slot_index)?;
                                self.b.emit_val(
                                    Op::LoadField(hval, FieldKind::Fixed, off, Repr::Tagged),
                                    None,
                                )
                            } else {
                                self.emit_load_dynamic_slot(hval, slot_index, fs)?
                            }
                        }
                        _ => return Err(BuildFailure::Unsupported),
                    };
                    self.b.terminate(Terminator::Jump {
                        target: merge_bb,
                        args: vec![v],
                    });
                    self.b.switch_to_block(miss_bb);
                }
                self.b.terminate(Terminator::Deopt {
                    fs,
                    reason: DeoptReason::ShapeMismatch,
                });
                self.b.switch_to_block(merge_bb);
                self.set_reg(dst, res, TypeSet::ANY_JS);
                if poly_fns
                    .iter()
                    .any(|f| self.snap.inline_callees.contains_key(&f.addr()))
                {
                    self.reg_known_fns[usize::from(dst)] = Some(poly_fns);
                }
                Ok(false)
            }
            IcPlan::Mono(MonoIc::ArrayLength) => {
                self.b.emit_void(Op::GuardDenseArray(obj), Some(fs));
                let len = self
                    .b
                    .emit_val(Op::Intrinsic(IntrinsicOp::ArrayLength(obj)), None);
                let zero = self.c_i32(0);
                let ok = self.b.emit_val(Op::CmpI32(IntCmp::Ge, len, zero), None);
                self.emit_deopt_if_false(ok, fs, DeoptReason::Overflow);
                self.box_set_i32(dst, len);
                Ok(false)
            }
            IcPlan::Mono(MonoIc::StringLength) => {
                self.b.emit_void(Op::GuardString(obj), Some(fs));
                let len = self
                    .b
                    .emit_val(Op::Intrinsic(IntrinsicOp::StringLength(obj)), None);
                self.box_set_i32(dst, len);
                Ok(false)
            }
            IcPlan::Mono(MonoIc::TypedArrayLength(kind)) => {
                self.b.emit_void(
                    Op::GuardProtector(ProtectorId::new(ProtectorKind::TypedArrayLength as u16)),
                    Some(fs),
                );
                let _ = self.b.emit_val(Op::LoadTypedData(obj, kind), Some(fs));
                let len = self.emit_typed_len_i32(obj, fs);
                self.box_set_i32(dst, len);
                Ok(false)
            }
            IcPlan::Mono(_) => Err(BuildFailure::Unsupported),
        }
    }

    pub(super) fn emit_set_named(
        &mut self,
        value: RegisterOperand,
        object: RegisterOperand,
        slot: IndexOperand,
        pc: u32,
        next_pc: u32,
    ) -> Result<bool, BuildFailure> {
        if let Some(slot_index) = self
            .ctor_store_slots
            .as_ref()
            .and_then(|m| m.get(&pc).copied())
        {
            let fs = self.frame_state(pc).ok_or(BuildFailure::Unsupported)?;
            let (obj, val) = (self.reg_val(object), self.reg_val(value));
            let off = fixed_slot_off(slot_index)?;
            if self.may_be_rc(value) {
                self.b.emit_void(Op::GuardNotRc(val), Some(fs));
            }
            let wb = self.may_be_object(value);
            self.b
                .emit_void(Op::StoreField(obj, FieldKind::Fixed, off, val, wb), None);
            return Ok(false);
        }
        self.is_pure_read_only = false;
        let fs = self.frame_state(pc).ok_or(BuildFailure::Unsupported)?;
        let (obj, val) = (self.reg_val(object), self.reg_val(value));
        let wb = self.may_be_object(value);
        match self.ic_plan(slot) {
            IcPlan::Mono(MonoIc::Uninitialized) => self.emit_cold_unreached_or_needs_fb(pc),
            IcPlan::Mono(MonoIc::OwnFixedStore { shape, slot_index }) => {
                let sref = self.consts.intern(shape);
                self.b.emit_void(Op::GuardShape(obj, sref), Some(fs));
                self.emit_fixed_store_unchecked(obj, value, val, slot_index, wb, fs, next_pc)?;
                Ok(false)
            }
            IcPlan::Mono(MonoIc::OwnDynamicStore {
                shape,
                dynamic_index,
            }) => {
                let sref = self.consts.intern(shape);
                self.b.emit_void(Op::GuardShape(obj, sref), Some(fs));
                self.emit_dynamic_store_unchecked(obj, val, dynamic_index, wb, fs)?;
                Ok(false)
            }
            IcPlan::Poly(entries) => {
                let merge_bb = self.b.create_block();
                for entry in entries {
                    let Some(shape) = entry.shape_cell() else {
                        return Err(BuildFailure::Unsupported);
                    };
                    let sref = self.consts.intern(shape);
                    let cond = self.b.emit_val(Op::TestShape(obj, sref), None);
                    let (hit_bb, miss_bb) = (self.b.create_block(), self.b.create_block());
                    self.b.terminate(Terminator::Branch {
                        cond,
                        then_target: hit_bb,
                        then_args: Vec::new(),
                        else_target: miss_bb,
                        else_args: Vec::new(),
                    });
                    self.b.switch_to_block(hit_bb);
                    match entry {
                        MonoIc::OwnFixedStore { slot_index, .. } => {
                            self.emit_fixed_store_unchecked(
                                obj, value, val, slot_index, wb, fs, next_pc,
                            )?;
                        }
                        MonoIc::OwnDynamicStore { dynamic_index, .. } => {
                            self.emit_dynamic_store_unchecked(obj, val, dynamic_index, wb, fs)?;
                        }
                        _ => return Err(BuildFailure::Unsupported),
                    }
                    self.b.terminate(Terminator::Jump {
                        target: merge_bb,
                        args: Vec::new(),
                    });
                    self.b.switch_to_block(miss_bb);
                }
                self.b.terminate(Terminator::Deopt {
                    fs,
                    reason: DeoptReason::ShapeMismatch,
                });
                self.b.switch_to_block(merge_bb);
                Ok(false)
            }
            IcPlan::Mono(_) => Err(BuildFailure::Unsupported),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn emit_fixed_store_unchecked(
        &mut self,
        obj: ValueId,
        val_reg: RegisterOperand,
        val: ValueId,
        slot_index: u32,
        wb: bool,
        fs: boa_mir::FsId,
        next_pc: u32,
    ) -> Result<(), BuildFailure> {
        let off = fixed_slot_off(slot_index)?;
        if matches!(self.inline_frame, Some(InlineFrame::Ctor { .. })) {
            let old = self.b.emit_val(
                Op::LoadField(obj, FieldKind::Fixed, off, Repr::Tagged),
                None,
            );
            self.b.emit_void(Op::GuardNotRc(old), Some(fs));
            if self.may_be_rc(val_reg) {
                self.b.emit_void(Op::GuardNotRc(val), Some(fs));
            }
            self.b
                .emit_void(Op::StoreField(obj, FieldKind::Fixed, off, val, wb), None);
            return Ok(());
        }
        let post_fs = self.frame_state(next_pc).ok_or(BuildFailure::Unsupported)?;
        let slot_i32 = i32::try_from(slot_index).map_err(|_| BuildFailure::Unsupported)?;
        if self.state_ty[usize::from(val_reg)] == TypeSet::STRING {
            let slot_raw = self.c_val(ConstVal::Raw(RawValue::from_i32(slot_i32)));
            let _ = self.b.emit_val(
                Op::CallRuntime(RuntimeFn::SetNamedGeneric, vec![obj, slot_raw, val]),
                Some(post_fs),
            );
            return Ok(());
        }
        let old = self.b.emit_val(
            Op::LoadField(obj, FieldKind::Fixed, off, Repr::Tagged),
            None,
        );
        let old_not_rc = self.b.emit_val(Op::TestNotRc(old), None);
        let (fast_bb, slow_bb, merge_bb) = (
            self.b.create_block(),
            self.b.create_block(),
            self.b.create_block(),
        );
        if self.may_be_rc(val_reg) {
            let chk_val = self.b.create_block();
            self.b.terminate(Terminator::Branch {
                cond: old_not_rc,
                then_target: chk_val,
                then_args: Vec::new(),
                else_target: slow_bb,
                else_args: Vec::new(),
            });
            self.b.switch_to_block(chk_val);
            let val_not_rc = self.b.emit_val(Op::TestNotRc(val), None);
            self.b.terminate(Terminator::Branch {
                cond: val_not_rc,
                then_target: fast_bb,
                then_args: Vec::new(),
                else_target: slow_bb,
                else_args: Vec::new(),
            });
        } else {
            self.b.terminate(Terminator::Branch {
                cond: old_not_rc,
                then_target: fast_bb,
                then_args: Vec::new(),
                else_target: slow_bb,
                else_args: Vec::new(),
            });
        }
        self.b.switch_to_block(fast_bb);
        self.b
            .emit_void(Op::StoreField(obj, FieldKind::Fixed, off, val, wb), None);
        self.b.terminate(Terminator::Jump {
            target: merge_bb,
            args: Vec::new(),
        });
        self.b.switch_to_block(slow_bb);
        let slot_raw = self.c_val(ConstVal::Raw(RawValue::from_i32(slot_i32)));
        let _ = self.b.emit_val(
            Op::CallRuntime(RuntimeFn::SetNamedGeneric, vec![obj, slot_raw, val]),
            Some(post_fs),
        );
        self.b.terminate(Terminator::Jump {
            target: merge_bb,
            args: Vec::new(),
        });
        self.b.switch_to_block(merge_bb);
        Ok(())
    }

    fn emit_dynamic_store_unchecked(
        &mut self,
        obj: ValueId,
        val: ValueId,
        dynamic_index: u32,
        wb: bool,
        fs: boa_mir::FsId,
    ) -> Result<(), BuildFailure> {
        let slots = self.b.emit_val(
            Op::LoadField(
                obj,
                FieldKind::Fixed,
                u32_off(OBJECT_SLOTS_OFFSET),
                Repr::Tagged,
            ),
            None,
        );
        self.b.emit_void(Op::GuardObject(slots), Some(fs));
        let used = self.b.emit_val(
            Op::LoadField(
                slots,
                FieldKind::Fixed,
                u32_off(SLOT_ARRAY_USED_OFFSET),
                Repr::Int32,
            ),
            None,
        );
        let idx_i32 = i32::try_from(dynamic_index).map_err(|_| BuildFailure::Unsupported)?;
        let idx_v = self.c_i32(idx_i32);
        self.b.emit_void(Op::GuardBounds(idx_v, used), Some(fs));
        let off = dynamic_slot_off(dynamic_index)?;
        let old = self.b.emit_val(
            Op::LoadField(slots, FieldKind::Fixed, off, Repr::Tagged),
            None,
        );
        self.b.emit_void(Op::GuardNotRc(old), Some(fs));
        self.b.emit_void(Op::GuardNotRc(val), Some(fs));
        self.b
            .emit_void(Op::StoreField(slots, FieldKind::Fixed, off, val, wb), None);
        Ok(())
    }

    pub(super) fn emit_get_keyed(
        &mut self,
        dst: RegisterOperand,
        key: RegisterOperand,
        receiver: RegisterOperand,
        object: RegisterOperand,
        slot: IndexOperand,
        pc: u32,
    ) -> Result<bool, BuildFailure> {
        if u32::from(receiver) != u32::from(object) {
            return Err(BuildFailure::Unsupported);
        }
        let fs = self.frame_state(pc).ok_or(BuildFailure::Unsupported)?;
        let obj = self.reg_val(object);
        match self.ic_plan(slot) {
            IcPlan::Mono(MonoIc::Uninitialized) => self.emit_cold_unreached_or_needs_fb(pc),
            IcPlan::Mono(MonoIc::DenseElementLoad) => {
                self.b.emit_void(Op::GuardDenseArray(obj), Some(fs));
                let elems = self.b.emit_val(
                    Op::LoadField(
                        obj,
                        FieldKind::Fixed,
                        u32_off(OBJECT_ELEMENTS_OFFSET),
                        Repr::Tagged,
                    ),
                    None,
                );
                self.b.emit_void(Op::GuardObject(elems), Some(fs));
                let cap = self.b.emit_val(
                    Op::LoadField(
                        elems,
                        FieldKind::Fixed,
                        u32_off(ELEMENTS_CAPACITY_OFFSET),
                        Repr::Int32,
                    ),
                    None,
                );
                let idx = self.guard_unbox_i32(key, fs);
                self.b.emit_void(Op::GuardBounds(idx, cap), Some(fs));
                let val = self.b.emit_val(Op::LoadElement(elems, idx), None);
                self.b.emit_void(Op::GuardNotHole(val), Some(fs));
                self.set_reg(dst, val, TypeSet::ANY_JS);
                Ok(false)
            }
            IcPlan::Mono(MonoIc::TypedElementLoad(kind)) => {
                let data = self.b.emit_val(Op::LoadTypedData(obj, kind), Some(fs));
                let len = self.emit_typed_len_i32(obj, fs);
                let idx = self.guard_unbox_i32(key, fs);
                self.b.emit_void(Op::GuardBounds(idx, len), Some(fs));
                let raw = self.b.emit_val(Op::LoadTypedRaw(data, idx, kind), None);
                match kind.repr_and_type().0 {
                    Repr::Int32 => self.box_set_i32(dst, raw),
                    Repr::Float64 => self.box_set_f64(dst, raw),
                    _ => return Err(BuildFailure::Unsupported),
                }
                Ok(false)
            }
            _ => Err(BuildFailure::Unsupported),
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn emit_set_keyed(
        &mut self,
        value: RegisterOperand,
        key: RegisterOperand,
        receiver: RegisterOperand,
        object: RegisterOperand,
        slot: IndexOperand,
        pc: u32,
        next_pc: u32,
    ) -> Result<bool, BuildFailure> {
        self.is_pure_read_only = false;
        if u32::from(receiver) != u32::from(object) {
            return Err(BuildFailure::Unsupported);
        }
        let fs = self.frame_state(pc).ok_or(BuildFailure::Unsupported)?;
        let (obj, val) = (self.reg_val(object), self.reg_val(value));
        match self.ic_plan(slot) {
            IcPlan::Mono(MonoIc::Uninitialized) => self.emit_cold_unreached_or_needs_fb(pc),
            IcPlan::Mono(MonoIc::DenseElementStore) => {
                if !matches!(self.inline_frame, Some(InlineFrame::Ctor { .. }))
                    && self.cur_strict == self.outer_strict
                {
                    self.b.emit_void(
                        Op::GuardProtector(ProtectorId::new(ProtectorKind::NoElements as u16)),
                        Some(fs),
                    );
                    let key_val = self.reg_val(key);
                    let idx = self.guard_unbox_i32(key, fs);
                    let post_fs = self.frame_state(next_pc).ok_or(BuildFailure::Unsupported)?;
                    let proto_ref = self.consts.intern(self.snap.array_proto);
                    let (slow_bb, merge_bb) = (self.b.create_block(), self.b.create_block());

                    let is_arr = self.b.emit_val(Op::TestDenseArray(obj, proto_ref), None);
                    let chk_elems = self.b.create_block();
                    self.b.terminate(Terminator::Branch {
                        cond: is_arr,
                        then_target: chk_elems,
                        then_args: Vec::new(),
                        else_target: slow_bb,
                        else_args: Vec::new(),
                    });

                    self.b.switch_to_block(chk_elems);
                    let elems = self.b.emit_val(
                        Op::LoadField(
                            obj,
                            FieldKind::Fixed,
                            u32_off(OBJECT_ELEMENTS_OFFSET),
                            Repr::Tagged,
                        ),
                        None,
                    );
                    let null_v = self.c_val(ConstVal::Null);
                    let is_null = self.b.emit_val(Op::CmpTaggedIdentity(elems, null_v), None);
                    let chk_bounds = self.b.create_block();
                    self.b.terminate(Terminator::Branch {
                        cond: is_null,
                        then_target: slow_bb,
                        then_args: Vec::new(),
                        else_target: chk_bounds,
                        else_args: Vec::new(),
                    });

                    self.b.switch_to_block(chk_bounds);
                    let cap = self.b.emit_val(
                        Op::LoadField(
                            elems,
                            FieldKind::Fixed,
                            u32_off(ELEMENTS_CAPACITY_OFFSET),
                            Repr::Int32,
                        ),
                        None,
                    );
                    let in_cap = self.b.emit_val(Op::CmpI32(IntCmp::Ult, idx, cap), None);
                    let chk_len = self.b.create_block();
                    self.b.terminate(Terminator::Branch {
                        cond: in_cap,
                        then_target: chk_len,
                        then_args: Vec::new(),
                        else_target: slow_bb,
                        else_args: Vec::new(),
                    });

                    self.b.switch_to_block(chk_len);
                    let len = self
                        .b
                        .emit_val(Op::Intrinsic(IntrinsicOp::ArrayLength(obj)), None);
                    let in_len = self.b.emit_val(Op::CmpI32(IntCmp::Ult, idx, len), None);
                    let chk_store = self.b.create_block();
                    self.b.terminate(Terminator::Branch {
                        cond: in_len,
                        then_target: chk_store,
                        then_args: Vec::new(),
                        else_target: slow_bb,
                        else_args: Vec::new(),
                    });

                    self.b.switch_to_block(chk_store);
                    let store_ok = self.b.emit_val(Op::TestDenseStore(obj, elems, val), None);
                    let chk_old = self.b.create_block();
                    self.b.terminate(Terminator::Branch {
                        cond: store_ok,
                        then_target: chk_old,
                        then_args: Vec::new(),
                        else_target: slow_bb,
                        else_args: Vec::new(),
                    });

                    self.b.switch_to_block(chk_old);
                    let old = self.b.emit_val(Op::LoadElement(elems, idx), None);
                    let old_not_rc = self.b.emit_val(Op::TestNotRc(old), None);
                    let fast_bb = self.b.create_block();
                    self.b.terminate(Terminator::Branch {
                        cond: old_not_rc,
                        then_target: fast_bb,
                        then_args: Vec::new(),
                        else_target: slow_bb,
                        else_args: Vec::new(),
                    });

                    self.b.switch_to_block(fast_bb);
                    let wb = self.may_be_object(value);
                    self.b
                        .emit_void(Op::StoreElement(elems, idx, val, wb), None);
                    self.b.terminate(Terminator::Jump {
                        target: merge_bb,
                        args: Vec::new(),
                    });

                    self.b.switch_to_block(slow_bb);
                    let _ = self.b.emit_val(
                        Op::CallRuntime(RuntimeFn::SetKeyedGeneric, vec![obj, key_val, val]),
                        Some(post_fs),
                    );
                    self.b.terminate(Terminator::Jump {
                        target: merge_bb,
                        args: Vec::new(),
                    });

                    self.b.switch_to_block(merge_bb);
                    return Ok(false);
                }
                self.b.emit_void(Op::GuardDenseArray(obj), Some(fs));
                let elems = self.b.emit_val(
                    Op::LoadField(
                        obj,
                        FieldKind::Fixed,
                        u32_off(OBJECT_ELEMENTS_OFFSET),
                        Repr::Tagged,
                    ),
                    None,
                );
                self.b.emit_void(Op::GuardObject(elems), Some(fs));
                self.b
                    .emit_void(Op::GuardDenseStore(obj, elems, val), Some(fs));
                let cap = self.b.emit_val(
                    Op::LoadField(
                        elems,
                        FieldKind::Fixed,
                        u32_off(ELEMENTS_CAPACITY_OFFSET),
                        Repr::Int32,
                    ),
                    None,
                );
                let idx = self.guard_unbox_i32(key, fs);
                self.b.emit_void(Op::GuardBounds(idx, cap), Some(fs));
                let old = self.b.emit_val(Op::LoadElement(elems, idx), None);
                self.b.emit_void(Op::GuardNotHole(old), Some(fs));
                self.b.emit_void(Op::GuardNotRc(old), Some(fs));
                let wb = self.may_be_object(value);
                self.b
                    .emit_void(Op::StoreElement(elems, idx, val, wb), None);
                Ok(false)
            }
            IcPlan::Mono(MonoIc::TypedElementStore(kind)) => {
                let data = self.b.emit_val(Op::LoadTypedData(obj, kind), Some(fs));
                let len = self.emit_typed_len_i32(obj, fs);
                let idx = self.guard_unbox_i32(key, fs);
                self.b.emit_void(Op::GuardBounds(idx, len), Some(fs));
                let unboxed = match kind.repr_and_type().0 {
                    Repr::Float64 => self.guard_unbox_f64(value, fs),
                    Repr::Int32 => {
                        if self.state_ty[usize::from(value)] == TypeSet::DOUBLE {
                            let f = self.guard_unbox_f64(value, fs);
                            self.b.emit_val(Op::TruncateToInt32(f), None)
                        } else {
                            self.guard_unbox_i32(value, fs)
                        }
                    }
                    _ => return Err(BuildFailure::Unsupported),
                };
                self.b
                    .emit_void(Op::StoreTypedRaw(data, idx, unboxed, kind), None);
                Ok(false)
            }
            _ => Err(BuildFailure::Unsupported),
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn emit_call_reg(
        &mut self,
        dst: RegisterOperand,
        this_reg: RegisterOperand,
        func: RegisterOperand,
        args_start: RegisterOperand,
        argument_count: IndexOperand,
        slot: IndexOperand,
        pc: u32,
        next_pc: u32,
        block_tail: &[DecodedInst],
    ) -> Result<bool, BuildFailure> {
        let fs = self.frame_state(pc).ok_or(BuildFailure::Unsupported)?;
        let (cstate, ctarget) = self
            .snap
            .call_entries
            .get(usize::from(slot))
            .copied()
            .unwrap_or((call_state::UNINITIALIZED, None));
        if cstate == call_state::UNINITIALIZED {
            return self.emit_cold_unreached_or_needs_fb(pc);
        }
        let argc = usize::from(argument_count);
        let start = usize::from(args_start);
        if start + argc > self.reg_count {
            return Err(BuildFailure::Unsupported);
        }

        if cstate == call_state::MONOMORPHIC_FN
            && let Some(target_cell) = ctarget
        {
            // Fast path 1: hardware-lowered `Math.*` intrinsics.
            if let Some((math_op, _)) = self
                .snap
                .math_fns
                .iter()
                .copied()
                .find(|&(_, cell)| cell == target_cell)
            {
                self.emit_math_intrinsic(math_op, dst, func, target_cell, (start, argc), fs)?;
                return Ok(false);
            }

            // Fast path 1b: inline `Array.prototype.push(v)` (1 arg) with cold slow-path fallback.
            if argc == 1
                && self.snap.array_push_fn == Some(target_cell)
                && !matches!(self.inline_frame, Some(InlineFrame::Ctor { .. }))
            {
                self.emit_inline_array_push(dst, this_reg, func, start, target_cell, fs, next_pc)?;
                return Ok(false);
            }

            // Fast path 1c: inline `Array.prototype.pop()` (0 args) with cold fallback.
            if argc == 0
                && self.snap.array_pop_fn == Some(target_cell)
                && !matches!(self.inline_frame, Some(InlineFrame::Ctor { .. }))
            {
                self.emit_inline_array_pop(dst, this_reg, func, target_cell, fs, next_pc)?;
                return Ok(false);
            }

            // Fast path 1d: allocation-free `RegExp.prototype.exec(s)` when match result is only
            // compared against `null` / tested for truthiness and dead afterward.
            if argc == 1
                && self.snap.regexp_exec_fn == Some(target_cell)
                && !matches!(self.inline_frame, Some(InlineFrame::Ctor { .. }))
                && is_result_only_null_or_bool_tested(
                    block_tail,
                    dst,
                    &self.live_in,
                    self.reg_count,
                )
            {
                self.is_pure_read_only = false;
                let callee = self.reg_val(func);
                let fref = self.consts.intern(target_cell);
                self.b.emit_void(Op::GuardFunction(callee, fref), Some(fs));
                let after_fs = self
                    .after_call_frame_state(next_pc, dst)
                    .ok_or(BuildFailure::Unsupported)?;
                let this_val = self.reg_val(this_reg);
                let input_val = self.state[start];
                let ret = self.b.emit_val(
                    Op::CallRuntime(RuntimeFn::ToBoolean, vec![this_val, input_val]),
                    Some(after_fs),
                );
                self.set_reg(dst, ret, TypeSet::ANY_JS);
                return Ok(false);
            }

            // Fast path 2: pure direct native self-recursion (`fib`, including CJS/ESM closure-scoped).
            if self.pure_for_self_call
                && !self.uses_this
                && argc <= 8
                && self.snap.self_fn == Some(target_cell)
            {
                let callee = self.reg_val(func);
                let fref = self.consts.intern(target_cell);
                self.b.emit_void(Op::GuardFunction(callee, fref), Some(fs));
                let needed = if self.env_stack_idx.is_some() {
                    usize::from(ENV_PARAM_IDX) + 1
                } else {
                    argc.max(self.max_arg_count as usize)
                };
                let mut call_args = Vec::with_capacity(needed);
                for i in 0..argc {
                    call_args.push(self.state[start + i]);
                }
                if needed > argc {
                    let undef = self.c_val(ConstVal::Undefined);
                    call_args.resize(needed, undef);
                }
                if self.env_stack_idx.is_some() {
                    call_args[usize::from(ENV_PARAM_IDX)] = self.env_param;
                }
                let ret = self.b.emit_val(Op::CallSelf(call_args), Some(fs));
                self.set_reg(dst, ret, TypeSet::ANY_JS);
                return Ok(false);
            }

            // Fast path 3: monomorphic small ordinary JS callee inlining.
            match self.try_emit_inlined_call(
                dst,
                this_reg,
                func,
                target_cell,
                (start, argc),
                (pc, next_pc),
                fs,
            )? {
                InlineOutcome::Continued => return Ok(false),
                InlineOutcome::Terminated => return Ok(true),
                InlineOutcome::NotInlined => {}
            }
        }

        // Fast path 4: 1–4 target polymorphic devirtualized inlining from `ProtoLoad` ICs.
        if let Some(candidates) = self.reg_known_fns[usize::from(func)].clone() {
            match self.try_emit_poly_inlined_call(
                dst,
                this_reg,
                func,
                &candidates,
                (start, argc),
                (pc, next_pc),
                fs,
            )? {
                InlineOutcome::Continued => return Ok(false),
                InlineOutcome::Terminated => return Ok(true),
                InlineOutcome::NotInlined => {}
            }
        }

        // General path: safepoint-backed `CallJs` -> `rt_t2_call_generic` (with T2-to-T2 fast path).
        if matches!(self.inline_frame, Some(InlineFrame::Ctor { .. })) {
            return Err(BuildFailure::Unsupported);
        }
        self.is_pure_read_only = false;
        let after_fs = self
            .after_call_frame_state(next_pc, dst)
            .ok_or(BuildFailure::Unsupported)?;
        let callee_val = self.reg_val(func);
        let this_val = self.reg_val(this_reg);
        let mut call_args = Vec::with_capacity(argc);
        for i in 0..argc {
            call_args.push(self.state[start + i]);
        }
        let ret = self.b.emit_val(
            Op::CallJs(CallTarget::Dynamic(callee_val), this_val, call_args),
            Some(after_fs),
        );
        self.set_reg(dst, ret, TypeSet::ANY_JS);
        Ok(false)
    }

    pub(super) fn emit_store_empty_object(
        &mut self,
        dst: RegisterOperand,
        pc: u32,
    ) -> Result<(), BuildFailure> {
        let (shape, words) = self.snap.empty_obj_shape.ok_or(BuildFailure::Unsupported)?;
        self.is_pure_read_only = false;
        let fs = self.frame_state(pc).ok_or(BuildFailure::Unsupported)?;
        let sref = self.consts.intern(shape);
        let obj = self.b.emit_val(Op::Allocate(sref, words), Some(fs));
        self.set_reg(dst, obj, TypeSet::OBJECT);
        Ok(())
    }

    pub(super) fn emit_store_object_literal(
        &mut self,
        dst: RegisterOperand,
        index: IndexOperand,
        pc: u32,
    ) -> Result<bool, BuildFailure> {
        let Some((shape, words)) = self
            .snap
            .object_literal_shapes
            .get(usize::from(index))
            .copied()
            .flatten()
        else {
            return self.emit_cold_unreached_or_needs_fb(pc);
        };
        self.is_pure_read_only = false;
        let fs = self.frame_state(pc).ok_or(BuildFailure::Unsupported)?;
        let sref = self.consts.intern(shape);
        let obj = self.b.emit_val(Op::Allocate(sref, words), Some(fs));
        self.set_reg(dst, obj, TypeSet::OBJECT);
        Ok(false)
    }

    pub(super) fn emit_store_literal(
        &mut self,
        dst: RegisterOperand,
        index: IndexOperand,
    ) -> Result<(), BuildFailure> {
        let Some(s) = self
            .snap
            .string_literals
            .get(usize::from(index))
            .and_then(|o| o.as_ref())
            .cloned()
        else {
            return Err(BuildFailure::Unsupported);
        };
        let tv = TracedValue::from_js_value(s.clone().into());
        let raw = tv.raw();
        drop(tv);
        self.string_consts.push(s);
        let v = self.c_val(ConstVal::Raw(raw));
        self.set_reg(dst, v, TypeSet::STRING);
        Ok(())
    }

    pub(super) fn emit_store_new_array(
        &mut self,
        dst: RegisterOperand,
        pc: u32,
    ) -> Result<(), BuildFailure> {
        let shape = self
            .snap
            .empty_array_shape
            .ok_or(BuildFailure::Unsupported)?;
        self.is_pure_read_only = false;
        let fs = self.frame_state(pc).ok_or(BuildFailure::Unsupported)?;
        let sref = self.consts.intern(shape);
        let arr = self.b.emit_val(Op::Allocate(sref, 5), Some(fs));
        let zero = self.c_i32(0);
        let _ = self
            .b
            .emit_val(Op::Intrinsic(IntrinsicOp::InitArrayHeader(arr, zero)), None);
        self.set_reg(dst, arr, TypeSet::OBJECT);
        Ok(())
    }

    pub(super) fn emit_store_array_literal(
        &mut self,
        dst: RegisterOperand,
        index: IndexOperand,
        pc: u32,
    ) -> Result<bool, BuildFailure> {
        let Some((shape, tpl_elems, len)) = self
            .snap
            .array_literals
            .get(usize::from(index))
            .copied()
            .flatten()
        else {
            return self.emit_cold_unreached_or_needs_fb(pc);
        };
        let len_i32 = i32::try_from(len).map_err(|_| BuildFailure::Unsupported)?;
        self.is_pure_read_only = false;
        let fs = self.frame_state(pc).ok_or(BuildFailure::Unsupported)?;
        let sref = self.consts.intern(shape);
        let tref = self.consts.intern(tpl_elems);
        let arr = self.b.emit_val(Op::Allocate(sref, 5), Some(fs));
        let len_v = self.c_i32(len_i32);
        let _ = self.b.emit_val(
            Op::Intrinsic(IntrinsicOp::InitArrayHeader(arr, len_v)),
            None,
        );
        let tpl_val = self.c_val(ConstVal::Heap(tref));
        self.b.emit_void(
            Op::StoreField(
                arr,
                FieldKind::Fixed,
                u32_off(OBJECT_ELEMENTS_OFFSET),
                tpl_val,
                true,
            ),
            None,
        );
        self.set_reg(dst, arr, TypeSet::OBJECT);
        Ok(false)
    }

    pub(super) fn emit_push_value_to_array(
        &mut self,
        value: RegisterOperand,
        array: RegisterOperand,
        next_pc: u32,
    ) -> Result<(), BuildFailure> {
        if matches!(self.inline_frame, Some(InlineFrame::Ctor { .. })) {
            return Err(BuildFailure::Unsupported);
        }
        self.is_pure_read_only = false;
        let post_fs = self.frame_state(next_pc).ok_or(BuildFailure::Unsupported)?;
        let arr = self.reg_val(array);
        let val = self.reg_val(value);
        let mode = self.c_val(ConstVal::Raw(RawValue::from_i32(1)));
        let _ = self.b.emit_val(
            Op::CallRuntime(RuntimeFn::GetKeyedGeneric, vec![arr, val, mode]),
            Some(post_fs),
        );
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn emit_inline_array_push(
        &mut self,
        dst: RegisterOperand,
        this_reg: RegisterOperand,
        func: RegisterOperand,
        arg_idx: usize,
        target_cell: CellPtr,
        fs: boa_mir::FsId,
        next_pc: u32,
    ) -> Result<(), BuildFailure> {
        self.is_pure_read_only = false;
        let callee = self.reg_val(func);
        let fref = self.consts.intern(target_cell);
        self.b.emit_void(Op::GuardFunction(callee, fref), Some(fs));
        self.b.emit_void(
            Op::GuardProtector(ProtectorId::new(ProtectorKind::NoElements as u16)),
            Some(fs),
        );
        let after_fs = self
            .after_call_frame_state(next_pc, dst)
            .ok_or(BuildFailure::Unsupported)?;
        let arr = self.reg_val(this_reg);
        let val = self.state[arg_idx];
        let val_wb = self.state_ty[arg_idx].contains(TypeSet::OBJECT);
        let proto_ref = self.consts.intern(self.snap.array_proto);

        let (slow_bb, merge_bb) = (self.b.create_block(), self.b.create_block());
        let res = self
            .b
            .add_block_param(merge_bb, Repr::Tagged, TypeSet::ANY_JS);

        let is_arr = self.b.emit_val(Op::TestDenseArray(arr, proto_ref), None);
        let chk_elems = self.b.create_block();
        self.b.terminate(Terminator::Branch {
            cond: is_arr,
            then_target: chk_elems,
            then_args: Vec::new(),
            else_target: slow_bb,
            else_args: Vec::new(),
        });

        self.b.switch_to_block(chk_elems);
        let elems = self.b.emit_val(
            Op::LoadField(
                arr,
                FieldKind::Fixed,
                u32_off(OBJECT_ELEMENTS_OFFSET),
                Repr::Tagged,
            ),
            None,
        );
        let null_v = self.c_val(ConstVal::Null);
        let is_null = self.b.emit_val(Op::CmpTaggedIdentity(elems, null_v), None);
        let chk_store = self.b.create_block();
        self.b.terminate(Terminator::Branch {
            cond: is_null,
            then_target: slow_bb,
            then_args: Vec::new(),
            else_target: chk_store,
            else_args: Vec::new(),
        });

        self.b.switch_to_block(chk_store);
        let store_ok = self.b.emit_val(Op::TestDenseStore(arr, elems, val), None);
        let chk_cap = self.b.create_block();
        self.b.terminate(Terminator::Branch {
            cond: store_ok,
            then_target: chk_cap,
            then_args: Vec::new(),
            else_target: slow_bb,
            else_args: Vec::new(),
        });

        self.b.switch_to_block(chk_cap);
        let len = self
            .b
            .emit_val(Op::Intrinsic(IntrinsicOp::ArrayLength(arr)), None);
        let cap = self.b.emit_val(
            Op::LoadField(
                elems,
                FieldKind::Fixed,
                u32_off(ELEMENTS_CAPACITY_OFFSET),
                Repr::Int32,
            ),
            None,
        );
        let in_cap = self.b.emit_val(Op::CmpI32(IntCmp::Ult, len, cap), None);
        let fast_bb = self.b.create_block();
        self.b.terminate(Terminator::Branch {
            cond: in_cap,
            then_target: fast_bb,
            then_args: Vec::new(),
            else_target: slow_bb,
            else_args: Vec::new(),
        });

        self.b.switch_to_block(fast_bb);
        self.b
            .emit_void(Op::StoreElement(elems, len, val, val_wb), None);
        let one = self.c_i32(1);
        let new_len = self
            .b
            .emit_val(Op::AddI32(len, one, OnOverflow::Wrap), None);
        let _ = self.b.emit_val(
            Op::Intrinsic(IntrinsicOp::SetArrayLength(arr, new_len)),
            None,
        );
        let boxed = self.b.emit_val(Op::BoxInt32(new_len), None);
        self.b.terminate(Terminator::Jump {
            target: merge_bb,
            args: vec![boxed],
        });

        self.b.switch_to_block(slow_bb);
        let mode = self.c_val(ConstVal::Raw(RawValue::from_i32(0)));
        let slow_res = self.b.emit_val(
            Op::CallRuntime(RuntimeFn::GetKeyedGeneric, vec![arr, val, mode]),
            Some(after_fs),
        );
        self.b.terminate(Terminator::Jump {
            target: merge_bb,
            args: vec![slow_res],
        });

        self.b.switch_to_block(merge_bb);
        self.set_reg(dst, res, TypeSet::ANY_JS);
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn emit_inline_array_pop(
        &mut self,
        dst: RegisterOperand,
        this_reg: RegisterOperand,
        func: RegisterOperand,
        target_cell: CellPtr,
        fs: boa_mir::FsId,
        next_pc: u32,
    ) -> Result<(), BuildFailure> {
        self.is_pure_read_only = false;
        let callee = self.reg_val(func);
        let fref = self.consts.intern(target_cell);
        self.b.emit_void(Op::GuardFunction(callee, fref), Some(fs));
        self.b.emit_void(
            Op::GuardProtector(ProtectorId::new(ProtectorKind::NoElements as u16)),
            Some(fs),
        );
        let after_fs = self
            .after_call_frame_state(next_pc, dst)
            .ok_or(BuildFailure::Unsupported)?;
        let arr = self.reg_val(this_reg);
        let proto_ref = self.consts.intern(self.snap.array_proto);

        let (slow_bb, merge_bb) = (self.b.create_block(), self.b.create_block());
        let res = self
            .b
            .add_block_param(merge_bb, Repr::Tagged, TypeSet::ANY_JS);

        let is_arr = self.b.emit_val(Op::TestDenseArray(arr, proto_ref), None);
        let chk_elems = self.b.create_block();
        self.b.terminate(Terminator::Branch {
            cond: is_arr,
            then_target: chk_elems,
            then_args: Vec::new(),
            else_target: slow_bb,
            else_args: Vec::new(),
        });

        self.b.switch_to_block(chk_elems);
        let elems = self.b.emit_val(
            Op::LoadField(
                arr,
                FieldKind::Fixed,
                u32_off(OBJECT_ELEMENTS_OFFSET),
                Repr::Tagged,
            ),
            None,
        );
        let null_v = self.c_val(ConstVal::Null);
        let is_null = self.b.emit_val(Op::CmpTaggedIdentity(elems, null_v), None);
        let chk_store = self.b.create_block();
        self.b.terminate(Terminator::Branch {
            cond: is_null,
            then_target: slow_bb,
            then_args: Vec::new(),
            else_target: chk_store,
            else_args: Vec::new(),
        });

        self.b.switch_to_block(chk_store);
        // An `Int32` dummy value checks `!NOT_EXTENSIBLE | !IS_PROTOTYPE | !WATCHED`, writable
        // `length`, and `!COW` uniformly across all 6 dense `ElementsKind`s.
        let dummy_i32 = self.c_val(ConstVal::Raw(RawValue::from_i32(0)));
        let store_ok = self
            .b
            .emit_val(Op::TestDenseStore(arr, elems, dummy_i32), None);
        let chk_len = self.b.create_block();
        self.b.terminate(Terminator::Branch {
            cond: store_ok,
            then_target: chk_len,
            then_args: Vec::new(),
            else_target: slow_bb,
            else_args: Vec::new(),
        });

        self.b.switch_to_block(chk_len);
        let len = self
            .b
            .emit_val(Op::Intrinsic(IntrinsicOp::ArrayLength(arr)), None);
        let zero = self.c_i32(0);
        let gt0 = self.b.emit_val(Op::CmpI32(IntCmp::Gt, len, zero), None);
        let chk_cap = self.b.create_block();
        self.b.terminate(Terminator::Branch {
            cond: gt0,
            then_target: chk_cap,
            then_args: Vec::new(),
            else_target: slow_bb,
            else_args: Vec::new(),
        });

        self.b.switch_to_block(chk_cap);
        let cap = self.b.emit_val(
            Op::LoadField(
                elems,
                FieldKind::Fixed,
                u32_off(ELEMENTS_CAPACITY_OFFSET),
                Repr::Int32,
            ),
            None,
        );
        let le_cap = self.b.emit_val(Op::CmpI32(IntCmp::Le, len, cap), None);
        let load_bb = self.b.create_block();
        self.b.terminate(Terminator::Branch {
            cond: le_cap,
            then_target: load_bb,
            then_args: Vec::new(),
            else_target: slow_bb,
            else_args: Vec::new(),
        });

        self.b.switch_to_block(load_bb);
        let one = self.c_i32(1);
        let new_len = self
            .b
            .emit_val(Op::SubI32(len, one, OnOverflow::Wrap), None);
        let val = self.b.emit_val(Op::LoadElement(elems, new_len), None);
        let hole = self.c_val(ConstVal::Hole);
        let is_hole = self.b.emit_val(Op::CmpTaggedIdentity(val, hole), None);
        let chk_rc = self.b.create_block();
        self.b.terminate(Terminator::Branch {
            cond: is_hole,
            then_target: slow_bb,
            then_args: Vec::new(),
            else_target: chk_rc,
            else_args: Vec::new(),
        });

        self.b.switch_to_block(chk_rc);
        let not_rc = self.b.emit_val(Op::TestNotRc(val), None);
        let fast_bb = self.b.create_block();
        self.b.terminate(Terminator::Branch {
            cond: not_rc,
            then_target: fast_bb,
            then_args: Vec::new(),
            else_target: slow_bb,
            else_args: Vec::new(),
        });

        self.b.switch_to_block(fast_bb);
        self.b
            .emit_void(Op::StoreElement(elems, new_len, hole, false), None);
        let _ = self.b.emit_val(
            Op::Intrinsic(IntrinsicOp::SetArrayLength(arr, new_len)),
            None,
        );
        self.b.terminate(Terminator::Jump {
            target: merge_bb,
            args: vec![val],
        });

        self.b.switch_to_block(slow_bb);
        let slow_res = self.b.emit_val(
            Op::CallJs(CallTarget::Known(fref), arr, Vec::new()),
            Some(after_fs),
        );
        self.b.terminate(Terminator::Jump {
            target: merge_bb,
            args: vec![slow_res],
        });

        self.b.switch_to_block(merge_bb);
        self.set_reg(dst, res, TypeSet::ANY_JS);
        Ok(())
    }

    pub(super) fn emit_init_in_object_slot(
        &mut self,
        object: RegisterOperand,
        value: RegisterOperand,
        index: IndexOperand,
        pc: u32,
        next_pc: u32,
    ) -> Result<(), BuildFailure> {
        self.is_pure_read_only = false;
        let fs = self.frame_state(pc).ok_or(BuildFailure::Unsupported)?;
        let (obj, val) = (self.reg_val(object), self.reg_val(value));
        let slot_idx = u32::from(index);
        let off = fixed_slot_off(slot_idx)?;
        let wb = self.may_be_object(value);
        if !self.may_be_rc(value) {
            self.b
                .emit_void(Op::StoreField(obj, FieldKind::Fixed, off, val, wb), None);
            return Ok(());
        }
        if matches!(self.inline_frame, Some(InlineFrame::Ctor { .. })) {
            self.b.emit_void(Op::GuardNotRc(val), Some(fs));
            self.b
                .emit_void(Op::StoreField(obj, FieldKind::Fixed, off, val, wb), None);
            return Ok(());
        }
        let post_fs = self.frame_state(next_pc).ok_or(BuildFailure::Unsupported)?;
        let slot_i32 = i32::try_from(slot_idx).map_err(|_| BuildFailure::Unsupported)?;
        if self.state_ty[usize::from(value)] == TypeSet::STRING {
            let slot_raw = self.c_val(ConstVal::Raw(RawValue::from_i32(slot_i32)));
            let _ = self.b.emit_val(
                Op::CallRuntime(RuntimeFn::SetNamedGeneric, vec![obj, slot_raw, val]),
                Some(post_fs),
            );
            return Ok(());
        }
        let not_rc = self.b.emit_val(Op::TestNotRc(val), None);
        let (fast_bb, slow_bb, merge_bb) = (
            self.b.create_block(),
            self.b.create_block(),
            self.b.create_block(),
        );
        self.b.terminate(Terminator::Branch {
            cond: not_rc,
            then_target: fast_bb,
            then_args: Vec::new(),
            else_target: slow_bb,
            else_args: Vec::new(),
        });
        self.b.switch_to_block(fast_bb);
        self.b
            .emit_void(Op::StoreField(obj, FieldKind::Fixed, off, val, wb), None);
        self.b.terminate(Terminator::Jump {
            target: merge_bb,
            args: Vec::new(),
        });
        self.b.switch_to_block(slow_bb);
        let slot_raw = self.c_val(ConstVal::Raw(RawValue::from_i32(slot_i32)));
        let _ = self.b.emit_val(
            Op::CallRuntime(RuntimeFn::SetNamedGeneric, vec![obj, slot_raw, val]),
            Some(post_fs),
        );
        self.b.terminate(Terminator::Jump {
            target: merge_bb,
            args: Vec::new(),
        });
        self.b.switch_to_block(merge_bb);
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn emit_construct_reg(
        &mut self,
        dst: RegisterOperand,
        func: RegisterOperand,
        args_start: RegisterOperand,
        argument_count: IndexOperand,
        slot: IndexOperand,
        pc: u32,
        next_pc: u32,
    ) -> Result<bool, BuildFailure> {
        let (cstate, ctarget) = self
            .snap
            .call_entries
            .get(usize::from(slot))
            .copied()
            .unwrap_or((call_state::UNINITIALIZED, None));
        if cstate == call_state::UNINITIALIZED {
            return self.emit_cold_unreached_or_needs_fb(pc);
        }
        let argc = usize::from(argument_count);
        let start = usize::from(args_start);
        if start + argc > self.reg_count {
            return Err(BuildFailure::Unsupported);
        }
        if cstate == call_state::MONOMORPHIC_FN
            && let Some(target_cell) = ctarget
        {
            if matches!(
                self.snap.inline_ctors.get(&target_cell.addr()),
                Some(CtorSnap::WarmingUp)
            ) {
                if !self.warm_for_cold_deopt {
                    return Err(BuildFailure::NeedsFeedback);
                }
            } else {
                let fs = self.frame_state(pc).ok_or(BuildFailure::Unsupported)?;
                self.is_pure_read_only = false;
                match self.try_emit_inlined_construct(dst, func, target_cell, (start, argc), fs)? {
                    InlineOutcome::Continued => return Ok(false),
                    InlineOutcome::Terminated => return Ok(true),
                    InlineOutcome::NotInlined => {}
                }
            }
        }
        if matches!(self.inline_frame, Some(InlineFrame::Ctor { .. })) {
            return Err(BuildFailure::Unsupported);
        }
        // General fallback: safepoint-backed `RuntimeFn::ConstructGeneric`.
        self.is_pure_read_only = false;
        let after_fs = self
            .after_call_frame_state(next_pc, dst)
            .ok_or(BuildFailure::Unsupported)?;
        let mut rt_args = Vec::with_capacity(argc + 1);
        rt_args.push(self.reg_val(func));
        for i in 0..argc {
            rt_args.push(self.state[start + i]);
        }
        let ret = self.b.emit_val(
            Op::CallRuntime(RuntimeFn::ConstructGeneric, rt_args),
            Some(after_fs),
        );
        self.set_reg(dst, ret, TypeSet::OBJECT);
        Ok(false)
    }

    fn emit_cold_unreached_or_needs_fb(&mut self, pc: u32) -> Result<bool, BuildFailure> {
        if self.can_soft_deopt_cold() {
            let fs = self.frame_state(pc).ok_or(BuildFailure::Unsupported)?;
            self.b.terminate(Terminator::Deopt {
                fs,
                reason: DeoptReason::GuardFail,
            });
            return Ok(true);
        }
        Err(BuildFailure::NeedsFeedback)
    }

    fn emit_math_intrinsic(
        &mut self,
        op: MathIntrinsic,
        dst: RegisterOperand,
        func: RegisterOperand,
        target_cell: CellPtr,
        arg_span: (usize, usize),
        fs: boa_mir::FsId,
    ) -> Result<(), BuildFailure> {
        let (args_start, argc) = arg_span;
        let callee = self.reg_val(func);
        let fref = self.consts.intern(target_cell);
        self.b.emit_void(Op::GuardFunction(callee, fref), Some(fs));
        match op {
            MathIntrinsic::Abs
            | MathIntrinsic::Sqrt
            | MathIntrinsic::Floor
            | MathIntrinsic::Ceil
            | MathIntrinsic::Trunc => {
                if argc < 1 {
                    return Err(BuildFailure::Unsupported);
                }
                let a = self.guard_unbox_f64_val(self.state[args_start], fs);
                let iop = match op {
                    MathIntrinsic::Abs => IntrinsicOp::MathAbsF64(a),
                    MathIntrinsic::Sqrt => IntrinsicOp::MathSqrtF64(a),
                    MathIntrinsic::Floor => IntrinsicOp::MathFloorF64(a),
                    MathIntrinsic::Ceil => IntrinsicOp::MathCeilF64(a),
                    MathIntrinsic::Trunc => IntrinsicOp::MathTruncF64(a),
                    _ => unreachable!(),
                };
                let res = self.b.emit_val(Op::Intrinsic(iop), None);
                self.box_set_f64(dst, res);
            }
            MathIntrinsic::Imul => {
                if argc < 2 {
                    return Err(BuildFailure::Unsupported);
                }
                let a = self.guard_unbox_i32_val(self.state[args_start], fs);
                let b = self.guard_unbox_i32_val(self.state[args_start + 1], fs);
                let res = self
                    .b
                    .emit_val(Op::Intrinsic(IntrinsicOp::MathImulI32(a, b)), None);
                self.box_set_i32(dst, res);
            }
            MathIntrinsic::Clz32 => {
                if argc < 1 {
                    return Err(BuildFailure::Unsupported);
                }
                let a = self.guard_unbox_i32_val(self.state[args_start], fs);
                let res = self
                    .b
                    .emit_val(Op::Intrinsic(IntrinsicOp::MathClz32I32(a)), None);
                self.box_set_i32(dst, res);
            }
        }
        Ok(())
    }

    pub(super) fn emit_load_dynamic_slot(
        &mut self,
        obj: ValueId,
        dynamic_index: u32,
        fs: boa_mir::FsId,
    ) -> Result<ValueId, BuildFailure> {
        let slots = self.b.emit_val(
            Op::LoadField(
                obj,
                FieldKind::Fixed,
                u32_off(OBJECT_SLOTS_OFFSET),
                Repr::Tagged,
            ),
            None,
        );
        self.b.emit_void(Op::GuardObject(slots), Some(fs));
        let off = dynamic_slot_off(dynamic_index)?;
        Ok(self.b.emit_val(
            Op::LoadField(slots, FieldKind::Fixed, off, Repr::Tagged),
            None,
        ))
    }

    fn emit_typed_len_i32(&mut self, obj: ValueId, fs: boa_mir::FsId) -> ValueId {
        self.b.emit_val(Op::LoadTypedLength(obj), Some(fs))
    }

    fn ic_plan(&self, slot: IndexOperand) -> IcPlan {
        self.snap
            .ic_entries
            .get(usize::from(slot))
            .cloned()
            .unwrap_or(IcPlan::Mono(MonoIc::Unsupported))
    }

    fn may_be_object(&self, reg: RegisterOperand) -> bool {
        let ty = self.state_ty[usize::from(reg)];
        ty.contains(TypeSet::OBJECT)
    }

    fn may_be_rc(&self, reg: RegisterOperand) -> bool {
        let ty = self.state_ty[usize::from(reg)];
        ty.intersects(TypeSet::STRING | TypeSet::SYMBOL | TypeSet::BIGINT)
    }

    fn guard_unbox_i32_val(&mut self, v: ValueId, fs: boa_mir::FsId) -> ValueId {
        self.b.emit_void(Op::GuardInt32(v), Some(fs));
        self.b.emit_val(Op::UnboxInt32(v), None)
    }

    fn guard_unbox_f64_val(&mut self, v: ValueId, fs: boa_mir::FsId) -> ValueId {
        self.b.emit_void(Op::GuardNumber(v), Some(fs));
        self.b.emit_val(Op::UnboxFloat64(v), None)
    }
}

fn fixed_slot_off(slot_index: u32) -> Result<u32, BuildFailure> {
    u32_off(INOBJECT_SLOTS_OFFSET)
        .checked_add(slot_index.checked_mul(8).ok_or(BuildFailure::Unsupported)?)
        .ok_or(BuildFailure::Unsupported)
}

fn dynamic_slot_off(dynamic_index: u32) -> Result<u32, BuildFailure> {
    u32_off(SLOT_ARRAY_DATA_OFFSET)
        .checked_add(
            dynamic_index
                .checked_mul(8)
                .ok_or(BuildFailure::Unsupported)?,
        )
        .ok_or(BuildFailure::Unsupported)
}

/// Checks whether a `RegExp.prototype.exec` result stored in `dst` is consumed solely by a
/// same-block `null` comparison or boolean test within the next few instructions and is dead
/// thereafter (e.g. `const m = re.exec(s); if (m === null) ...`).
fn is_result_only_null_or_bool_tested(
    block_tail: &[DecodedInst],
    dst: RegisterOperand,
    live_in: &FxHashMap<u32, u128>,
    reg_count: usize,
) -> bool {
    let is_dead_at = |pc: u32, reg: usize| -> bool {
        if reg >= reg_count || reg >= 128 {
            return false;
        }
        let mask = live_in.get(&pc).copied().unwrap_or(u128::MAX);
        ((mask >> reg) & 1) == 0
    };
    let mut tracked = usize::from(dst);
    let mut null_mask: u128 = 0;
    for item in block_tail.iter().take(4) {
        match item.instr {
            Instruction::StoreNull { dst: nd } => {
                let n = usize::from(nd);
                if n == tracked {
                    return true;
                }
                if n < 128 {
                    null_mask |= 1u128 << n;
                }
            }
            Instruction::Move { dst: md, src: ms } => {
                let (d, s) = (usize::from(md), usize::from(ms));
                if d < 128 {
                    if s < 128 && ((null_mask >> s) & 1) != 0 {
                        null_mask |= 1u128 << d;
                    } else {
                        null_mask &= !(1u128 << d);
                    }
                }
                if s == tracked {
                    if !is_dead_at(item.next_pc, tracked) {
                        return false;
                    }
                    tracked = d;
                } else if d == tracked {
                    return true;
                }
            }
            Instruction::StrictEq {
                dst: cd, lhs, rhs, ..
            }
            | Instruction::StrictNotEq {
                dst: cd, lhs, rhs, ..
            }
            | Instruction::Eq {
                dst: cd, lhs, rhs, ..
            }
            | Instruction::NotEq {
                dst: cd, lhs, rhs, ..
            } => {
                let (l, r, d) = (usize::from(lhs), usize::from(rhs), usize::from(cd));
                let l_null = l < 128 && ((null_mask >> l) & 1) != 0;
                let r_null = r < 128 && ((null_mask >> r) & 1) != 0;
                if (l == tracked && r_null) || (r == tracked && l_null) {
                    return d == tracked || is_dead_at(item.next_pc, tracked);
                }
                return false;
            }
            Instruction::JumpIfNotEqual { address, lhs, rhs } => {
                let (l, r) = (usize::from(lhs), usize::from(rhs));
                let l_null = l < 128 && ((null_mask >> l) & 1) != 0;
                let r_null = r < 128 && ((null_mask >> r) & 1) != 0;
                if (l == tracked && r_null) || (r == tracked && l_null) {
                    return is_dead_at(item.next_pc, tracked)
                        && is_dead_at(u32::from(address), tracked);
                }
                return false;
            }
            Instruction::JumpIfTrue { address, value }
            | Instruction::JumpIfFalse { address, value }
            | Instruction::JumpIfNullOrUndefined { address, value } => {
                if usize::from(value) == tracked {
                    return is_dead_at(item.next_pc, tracked)
                        && is_dead_at(u32::from(address), tracked);
                }
                return false;
            }
            Instruction::LogicalNot { value } => {
                return usize::from(value) == tracked;
            }
            _ => return false,
        }
    }
    false
}
