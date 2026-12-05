//! T2 MIR lowering for property ICs, prototype loads, dense & typed arrays, lexical bindings,
//! `this`, `Math.*` intrinsics, and direct self-recursive calls (JIT v2 J7-2b1).

#![cfg_attr(not(test), forbid(clippy::unwrap_used))]

use boa_heap::{CellPtr, RawValue, ValueTag, cell_ptr_from_raw_value};
use boa_jit_abi::{
    CONTEXT_SLOTS_OFFSET, ELEMENTS_CAPACITY_OFFSET, ElementsKind, FeedbackIcState,
    INOBJECT_SLOTS_OFFSET, OBJECT_ELEMENTS_OFFSET, OBJECT_SLOTS_OFFSET, RuntimeFn,
    SLOT_ARRAY_DATA_OFFSET, SLOT_ARRAY_USED_OFFSET, call_state,
};

// Compile-time check that `boa_mir`'s `STRING_LENGTH_OFFSET` (40) matches `JsStringVTable::len`.
const _: () = assert!(boa_string::JS_STRING_LEN_OFFSET == 40);
use boa_mir::{
    CallTarget, ConstVal, DeoptReason, FieldKind, HeapRef, IntCmp, IntrinsicOp, Op, ProtectorId,
    Repr, Terminator, TypeSet, TypedArrayKind as MirTypedKind, ValueId,
};
use rustc_hash::FxHashMap;

use crate::Context;
use crate::object::cell::{cell_get_inobject_raw, cell_header, cell_is_function, cell_shape_ptr};
use crate::object::dictionary::{NAME_DICT_VERSION_OFFSET, NameDictionary};
use crate::object::protectors::ProtectorKind;
use crate::object::shape::ShapeView;
use crate::object::shape::v2::ShapeCell;
use crate::object::slots::SlotArray;
use crate::property::PropertyKey;
use crate::vm::CodeBlock;
use crate::vm::cache_ir::{CacheIrStub, FastStub, IcKind};
use crate::vm::feedback::FeedbackVector;
use crate::vm::opcode::{IndexOperand, RegisterOperand};
use boa_ast::scope::BindingLocatorScope;

use super::graph::{BuildFailure, GraphCtx, InlineFrame};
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
    pub(crate) bindings: Vec<BindingMeta>,
    pub(crate) empty_obj_shape: Option<AllocShape>,
    pub(crate) object_literal_shapes: Vec<Option<AllocShape>>,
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
            bindings,
            empty_obj_shape,
            object_literal_shapes,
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
        let key = PropertyKey::String(crate::JsString::from(name));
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
    ) -> Result<bool, BuildFailure> {
        if let Some(slot_index) = self
            .ctor_store_slots
            .as_ref()
            .and_then(|m| m.get(&pc).copied())
        {
            let fs = self.frame_state(pc).ok_or(BuildFailure::Unsupported)?;
            let (obj, val) = (self.reg_val(object), self.reg_val(value));
            let off = fixed_slot_off(slot_index)?;
            self.b.emit_void(Op::GuardNotRc(val), Some(fs));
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
                self.emit_fixed_store_unchecked(obj, val, slot_index, wb, fs)?;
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
                self.b.emit_void(Op::GuardNotRc(val), Some(fs));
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
                            self.emit_fixed_store_unchecked(obj, val, slot_index, wb, fs)?;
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

    fn emit_fixed_store_unchecked(
        &mut self,
        obj: ValueId,
        val: ValueId,
        slot_index: u32,
        wb: bool,
        fs: boa_mir::FsId,
    ) -> Result<(), BuildFailure> {
        let off = fixed_slot_off(slot_index)?;
        let old = self.b.emit_val(
            Op::LoadField(obj, FieldKind::Fixed, off, Repr::Tagged),
            None,
        );
        self.b.emit_void(Op::GuardNotRc(old), Some(fs));
        self.b.emit_void(Op::GuardNotRc(val), Some(fs));
        self.b
            .emit_void(Op::StoreField(obj, FieldKind::Fixed, off, val, wb), None);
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

    pub(super) fn emit_set_keyed(
        &mut self,
        value: RegisterOperand,
        key: RegisterOperand,
        receiver: RegisterOperand,
        object: RegisterOperand,
        slot: IndexOperand,
        pc: u32,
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

    pub(super) fn emit_init_in_object_slot(
        &mut self,
        object: RegisterOperand,
        value: RegisterOperand,
        index: IndexOperand,
        pc: u32,
    ) -> Result<(), BuildFailure> {
        self.is_pure_read_only = false;
        let fs = self.frame_state(pc).ok_or(BuildFailure::Unsupported)?;
        let (obj, val) = (self.reg_val(object), self.reg_val(value));
        let off = fixed_slot_off(u32::from(index))?;
        self.b.emit_void(Op::GuardNotRc(val), Some(fs));
        let wb = self.may_be_object(value);
        self.b
            .emit_void(Op::StoreField(obj, FieldKind::Fixed, off, val, wb), None);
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
