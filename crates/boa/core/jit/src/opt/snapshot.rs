//! Compile-time IC, binding, shape, and inline-candidate snapshots for T2 MIR building.

#![cfg_attr(not(test), forbid(clippy::unwrap_used))]

use boa_ast::scope::BindingLocatorScope;
use boa_heap::{CellPtr, RawValue, ValueTag, cell_ptr_from_raw_value};
use boa_jit_abi::{ElementsKind, FeedbackIcState, InstanceType, call_state};
use boa_mir::{HeapRef, TypeSet, TypedArrayKind as MirTypedKind};
use boa_string::JsString;
use rustc_hash::FxHashMap;

use boa_core::Context;
use boa_core::JsValue;
use boa_core::builtins::map::ordered_map::OrderedMap;
use boa_core::builtins::set::ordered_set::OrderedSet;
use boa_core::builtins::typed_array::{TypedArray, TypedArrayKind};
use boa_core::builtins::weak_map::NativeWeakMap;
use boa_core::builtins::weak_set::NativeWeakSet;
use boa_core::native_function::{NativeFunctionObject, NativeFunctionPointer};
use boa_core::object::cell::{
    cell_function_home_object_ptr, cell_get_inobject_raw, cell_header, cell_is_function,
    cell_shape_ptr, cell_try_downcast_ref,
};
use boa_core::object::dictionary::NameDictionary;
use boa_core::object::shape::ShapeView;
use boa_core::object::shape::v2::{PropertyKind, ShapeCell, SlotLocation};
use boa_core::object::slots::SlotArray;
use boa_core::property::PropertyKey;
use boa_core::vm::cache_ir::{CacheIrStub, FastStub, IcKind};
use boa_core::vm::feedback::FeedbackVector;
use boa_core::vm::{CodeBlock, Constant};

use super::inline::{
    CtorSnap, InlineCallee, snapshot_inline_callee, snapshot_inline_callee_sfi,
    snapshot_inline_ctor,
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

    pub(crate) fn into_cells(self) -> Vec<CellPtr> {
        self.cells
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

#[derive(Clone, Copy, PartialEq, Eq)]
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
    ProtoGetter {
        shape: CellPtr,
        validity: CellPtr,
        getter: CellPtr,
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
    StringChar,
    TypedArrayLength {
        kind: MirTypedKind,
        subclass: Option<(CellPtr, CellPtr)>,
    },
    DenseElementLoad,
    DenseElementStore,
    TypedElementLoad(MirTypedKind),
    TypedElementStore(MirTypedKind),
}

impl MonoIc {
    pub(super) const fn shape_cell(self) -> Option<CellPtr> {
        match self {
            Self::OwnFixedLoad { shape, .. }
            | Self::OwnDynamicLoad { shape, .. }
            | Self::ProtoLoad { shape, .. }
            | Self::ProtoGetter { shape, .. }
            | Self::OwnFixedStore { shape, .. }
            | Self::OwnDynamicStore { shape, .. } => Some(shape),
            Self::TypedArrayLength {
                subclass: Some((shape, _)),
                ..
            } => Some(shape),
            _ => None,
        }
    }
}

/// Snapshot of a property/element IC site: monomorphic, 2–4 shape polymorphic, or up to 8-shape
/// megamorphic-cache-backed polymorphic dispatch chain with zero-deopt generic miss fallback.
#[derive(Clone)]
pub(crate) enum IcPlan {
    Mono(MonoIc),
    Poly(Vec<MonoIc>),
    MegaPoly(Vec<MonoIc>),
}

/// Maximum number of distinct shapes inlined in a T2 polymorphic IC chain.
const MAX_POLY_SHAPES: usize = 4;
/// Maximum number of live megamorphic-cache shapes materialized for a `FeedbackIcState::Megamorphic` slot.
const MAX_MEGA_POLY_SHAPES: usize = 8;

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
    ModuleDeclarative {
        env_cell: CellPtr,
        slot_idx: u32,
    },
    StackDeclarative {
        env_idx: u32,
        parent_hops: u8,
        slot_idx: u32,
        is_lexical: bool,
        can_store: bool,
        mutated_ctx: Option<CellPtr>,
    },
    StackConst {
        env_idx: u32,
        parent_hops: u8,
        expected_ctx: CellPtr,
        val: GlobalConstVal,
        validity: CellPtr,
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

/// Intermediate prototype guard `(obj, shape, Option<(dict, version)>)` ensuring a key is absent.
pub(crate) type ProtoMissingGuard = (CellPtr, CellPtr, Option<(CellPtr, u32)>);

/// Dictionary-mode property inherited from a builtin prototype (1-hop or 2-hop via `mid_guard`).
#[derive(Clone, Copy)]
pub(crate) struct ProtoDictEntry {
    pub(crate) inst_shape: CellPtr,
    pub(crate) mid_guard: Option<ProtoMissingGuard>,
    pub(crate) holder_proto: CellPtr,
    pub(crate) dslot: DictSlot,
}

/// Backing storage location for a resolved `super.<prop>` data property on its holder.
#[derive(Clone, Copy)]
pub(crate) enum SuperSlotLoc {
    InObject { shape: CellPtr, slot_index: u32 },
    OutOfObject { shape: CellPtr, dynamic_index: u32 },
    Dict(DictSlot),
}

/// Resolved `super.<prop>` data-slot lookup along `[[HomeObject]].[[Prototype]]`'s chain.
#[derive(Clone)]
pub(crate) struct SuperPropSlot {
    /// Intermediate prototype objects between `super_proto` and `holder` (exclusive) guarded
    /// against property shadowing.
    pub(crate) missing_guards: Vec<ProtoMissingGuard>,
    pub(crate) holder: CellPtr,
    pub(crate) slot: SuperSlotLoc,
    pub(crate) known_fn: Option<CellPtr>,
}

/// Compile-time `super` home-object and prototype-chain metadata for class/object methods.
#[derive(Clone)]
pub(crate) struct SuperMeta {
    pub(crate) func: CellPtr,
    pub(crate) home_obj: CellPtr,
    pub(crate) home_shape: CellPtr,
    pub(crate) super_proto: CellPtr,
    pub(crate) slots: Vec<Option<SuperPropSlot>>,
}

/// Pre-validated `(ShapeCell, instance_words)` pair for inline ordinary object allocation.
pub(crate) type AllocShape = (CellPtr, u16);

/// Compile-time snapshot of live feedback, realm objects, and binding metadata (zero GC).
pub(crate) struct OptSnapshot {
    pub(crate) deopt_count: u16,
    pub(crate) invocation_count: u32,
    pub(crate) profiler_ticks: u16,
    pub(crate) fb_bits: Vec<u8>,
    pub(crate) ic_entries: Vec<IcPlan>,
    /// Unambiguous monomorphic named-load IC per `ic_index`, reused by unvisited cold sites.
    pub(crate) fallback_named_get_ic: Vec<Option<MonoIc>>,
    /// Unambiguous monomorphic named-store IC per `ic_index`, reused by unvisited cold sites.
    pub(crate) fallback_named_set_ic: Vec<Option<MonoIc>>,
    pub(crate) call_entries: Vec<(u8, Option<CellPtr>)>,
    /// Live example closures for `call_state::POLYMORPHIC` call slots (2–4 distinct SFIs).
    pub(crate) poly_call_entries: Vec<Vec<CellPtr>>,
    /// Recorded receiver JS function targets for `Function.prototype.call` sites (`h.call(...)`).
    pub(crate) fn_call_recv_entries: Vec<(u8, Vec<CellPtr>)>,
    pub(crate) global_object: CellPtr,
    pub(crate) global_dict_slots: Vec<Option<DictSlot>>,
    pub(crate) builtin_dict_slots: Vec<Vec<DictSlot>>,
    pub(crate) proto_dict_slots: Vec<Vec<ProtoDictEntry>>,
    pub(crate) array_shapes: Vec<CellPtr>,
    pub(crate) array_proto: CellPtr,
    pub(crate) array_proto_dict_slots: Vec<Option<DictSlot>>,
    pub(crate) string_proto: CellPtr,
    pub(crate) string_proto_dict_slots: Vec<Option<DictSlot>>,
    pub(crate) global_env_len: Option<usize>,
    pub(crate) global_env_validity: Option<CellPtr>,
    pub(crate) self_fn: Option<CellPtr>,
    pub(crate) math_fns: Vec<(MathIntrinsic, CellPtr)>,
    pub(crate) array_push_fn: Option<CellPtr>,
    pub(crate) array_pop_fn: Option<CellPtr>,
    pub(crate) array_is_array_fn: Option<CellPtr>,
    pub(crate) function_call_fn: Option<CellPtr>,
    pub(crate) regexp_exec_fn: Option<CellPtr>,
    pub(crate) regexp_test_fn: Option<CellPtr>,
    pub(crate) parse_float_fn: Option<CellPtr>,
    pub(crate) number_fn: Option<CellPtr>,
    pub(crate) is_nan_fn: Option<CellPtr>,
    pub(crate) string_char_code_at_fn: Option<CellPtr>,
    pub(crate) string_starts_with_fn: Option<CellPtr>,
    pub(crate) string_ends_with_fn: Option<CellPtr>,
    pub(crate) string_slice_fn: Option<CellPtr>,
    pub(crate) string_index_of_fn: Option<CellPtr>,
    pub(crate) string_includes_fn: Option<CellPtr>,
    pub(crate) map_ctor_fn: Option<CellPtr>,
    pub(crate) map_default_shape: Option<CellPtr>,
    pub(crate) set_ctor_fn: Option<CellPtr>,
    pub(crate) map_get_fn: Option<CellPtr>,
    pub(crate) map_set_fn: Option<CellPtr>,
    pub(crate) map_has_fn: Option<CellPtr>,
    pub(crate) map_delete_fn: Option<CellPtr>,
    pub(crate) set_add_fn: Option<CellPtr>,
    pub(crate) set_has_fn: Option<CellPtr>,
    pub(crate) set_delete_fn: Option<CellPtr>,
    pub(crate) weak_map_get_fn: Option<CellPtr>,
    pub(crate) weak_map_set_fn: Option<CellPtr>,
    pub(crate) weak_map_has_fn: Option<CellPtr>,
    pub(crate) weak_map_delete_fn: Option<CellPtr>,
    pub(crate) reflect_get_fn: Option<CellPtr>,
    pub(crate) object_has_own_property_fn: Option<CellPtr>,
    pub(crate) object_has_own_fn: Option<CellPtr>,
    pub(crate) bindings: Vec<BindingMeta>,
    pub(crate) string_literals: Vec<Option<JsString>>,
    /// Immortal `PermSpace` `StringCell` (`HEAP_STRING_TAG`) equivalents for short Latin-1 literals.
    pub(crate) string_literal_raws: Vec<Option<RawValue>>,
    /// Single Latin-1 byte for 1-byte Latin-1 string literals (paired with `string_literal_raws`).
    pub(crate) string_literal_bytes: Vec<Option<u8>>,
    pub(crate) empty_obj_shape: Option<AllocShape>,
    pub(crate) object_literal_shapes: Vec<Option<AllocShape>>,
    pub(crate) empty_array_shape: Option<CellPtr>,
    /// Pre-resolved dense array shapes transitioned from `empty_array_shape`:
    /// `[PackedInt32, PackedNumber, PackedAny]`.
    pub(crate) packed_array_shapes: [Option<CellPtr>; 3],
    pub(crate) array_literals: Vec<Option<(CellPtr, CellPtr, u32)>>,
    pub(crate) is_length_ic: Vec<bool>,
    /// Property key strings from `CodeBlock::ic` for megamorphic named get/set runtime fallback.
    pub(crate) ic_names: Vec<JsString>,
    pub(crate) super_meta: Option<SuperMeta>,
    pub(crate) inline_callees: FxHashMap<usize, InlineCallee>,
    pub(crate) sfi_inline_callees: FxHashMap<usize, InlineCallee>,
    pub(crate) inline_ctors: FxHashMap<usize, CtorSnap>,
}

impl OptSnapshot {
    #[inline]
    pub(crate) fn is_length_ic(&self, ic_index: boa_core::vm::opcode::IndexOperand) -> bool {
        self.is_length_ic
            .get(usize::from(ic_index))
            .copied()
            .unwrap_or(false)
    }

    pub(crate) fn capture(
        context: &mut Context,
        code: &CodeBlock,
        fb_cell: Option<CellPtr>,
        warm_for_cold_deopt: bool,
    ) -> Self {
        Self::capture_with_depth_and_env(
            context,
            code,
            fb_cell,
            0,
            warm_for_cold_deopt,
            None,
            None,
            false,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn capture_with_depth_and_env(
        context: &mut Context,
        code: &CodeBlock,
        fb_cell: Option<CellPtr>,
        depth: u8,
        warm_for_cold_deopt: bool,
        callee_env_cell: Option<CellPtr>,
        callee_fn: Option<CellPtr>,
        sfi_mode: bool,
    ) -> Self {
        let function_proto_obj = context.intrinsics().constructors().function().prototype();
        let function_call_fn = snapshot_builtin_method(
            &function_proto_obj,
            "call",
            boa_core::builtins::function::BuiltInFunctionObject::call,
        );
        let mut fb_bits = Vec::new();
        let mut ic_entries = Vec::new();
        let mut call_entries = Vec::new();
        let mut poly_call_entries = Vec::new();
        let mut fn_call_recv_entries = Vec::new();
        let invocation_count = fb_cell.map_or(0, FeedbackVector::invocation_count);
        let profiler_ticks = fb_cell.map_or(0, FeedbackVector::profiler_ticks);
        if let Some(fb) = fb_cell {
            let slots = FeedbackVector::slots(fb);
            let mut slot_named_site: Vec<Option<(bool, usize)>> = Vec::new();
            let has_megamorphic = slots.iter().any(|s| {
                s.kind == boa_jit_abi::FeedbackSlotKind::Ic as u8
                    && FeedbackIcState::from_u8(s.bits.get()) == FeedbackIcState::Megamorphic
            });
            if has_megamorphic {
                slot_named_site.resize(slots.len(), None);
                let bytes = &code.bytecode.bytes;
                let mut pc = 0usize;
                while pc < bytes.len() {
                    let (instr, next_pc) = code.bytecode.next_instruction(pc);
                    match instr {
                        boa_core::vm::opcode::Instruction::GetPropertyByName {
                            ic_index,
                            slot,
                            ..
                        }
                        | boa_core::vm::opcode::Instruction::GetNameGlobal {
                            ic_index, slot, ..
                        } => {
                            let idx = usize::from(slot);
                            if idx < slot_named_site.len() {
                                slot_named_site[idx] = Some((false, usize::from(ic_index)));
                            }
                        }
                        boa_core::vm::opcode::Instruction::SetPropertyByName {
                            ic_index,
                            slot,
                            ..
                        } => {
                            let idx = usize::from(slot);
                            if idx < slot_named_site.len() {
                                slot_named_site[idx] = Some((true, usize::from(ic_index)));
                            }
                        }
                        _ => {}
                    }
                    pc = next_pc;
                }
            }
            fb_bits.reserve(slots.len());
            ic_entries.reserve(slots.len());
            call_entries.reserve(slots.len());
            poly_call_entries.reserve(slots.len());
            fn_call_recv_entries.reserve(slots.len());
            for (idx, s) in slots.iter().enumerate() {
                fb_bits.push(s.bits.get());
                #[allow(clippy::cast_possible_truncation)]
                let slot_u32 = idx as u32;
                let is_ic = s.kind == boa_jit_abi::FeedbackSlotKind::Ic as u8;
                let is_call = s.kind == boa_jit_abi::FeedbackSlotKind::Call as u8;
                ic_entries.push(if is_ic {
                    let named_site =
                        slot_named_site
                            .get(idx)
                            .copied()
                            .flatten()
                            .and_then(|(is_set, ic_idx)| {
                                code.ic.get(ic_idx).map(|name| (is_set, name))
                            });
                    snapshot_ic_slot(context, fb, slot_u32, named_site)
                } else {
                    IcPlan::Mono(MonoIc::Unsupported)
                });
                let (cstate, ctarget) = if is_call {
                    let (st, tgt, _) = FeedbackVector::call_feedback(fb, slot_u32);
                    (st, tgt)
                } else {
                    (call_state::UNINITIALIZED, None)
                };
                call_entries.push((cstate, ctarget));
                if is_call && cstate == call_state::POLYMORPHIC {
                    let targets: Vec<CellPtr> = FeedbackVector::poly_call_targets(fb, slot_u32)
                        .into_iter()
                        .flatten()
                        .collect();
                    poly_call_entries.push(targets);
                } else {
                    poly_call_entries.push(Vec::new());
                }
                if is_call
                    && cstate == call_state::MONOMORPHIC_FN
                    && ctarget.is_some()
                    && ctarget == function_call_fn
                {
                    let (rstate, rtargets) = FeedbackVector::call_receiver_feedback(fb, slot_u32);
                    let list: Vec<CellPtr> = rtargets.into_iter().flatten().collect();
                    fn_call_recv_entries.push((rstate, list));
                } else {
                    fn_call_recv_entries.push((call_state::UNINITIALIZED, Vec::new()));
                }
            }
        }
        let self_fn = (!sfi_mode).then_some(callee_fn).flatten().or_else(|| {
            (depth == 0)
                .then(|| {
                    context
                        .vm
                        .frames
                        .last()
                        .filter(|f| f.function_index() < context.vm.stack.len())
                        .and_then(|f| context.vm.stack.get_function(f))
                        .map(|o| o.cell_ptr())
                })
                .flatten()
        });
        let super_meta = self_fn.and_then(|f| snapshot_super_meta(code, f));
        let bindings =
            snapshot_bindings(context, code, depth, callee_env_cell, callee_fn, sfi_mode);
        let is_length_ic: Vec<bool> = code
            .ic
            .iter()
            .map(|name| *name == boa_core::js_str!("length"))
            .collect();
        let ic_names: Vec<JsString> = code.ic.iter().cloned().collect();
        let global_object = context.global_object().cell_ptr();
        let (global_dict_slots, global_env_len, global_env_validity) =
            snapshot_global_dict_slots(context, code, global_object);
        let builtin_dict_slots = snapshot_builtin_obj_dict_slots(context, code);
        let proto_dict_slots = snapshot_builtin_proto_dict_slots(context, code);
        let array_base_shape = context.intrinsics().templates().array().shape().cell_ptr();
        let array_proto = context
            .intrinsics()
            .constructors()
            .array()
            .prototype()
            .cell_ptr();
        let (array_shapes, array_proto_dict_slots) =
            snapshot_array_proto_dict_slots(code, array_base_shape, array_proto);
        let string_proto = context
            .intrinsics()
            .constructors()
            .string()
            .prototype()
            .cell_ptr();
        let mut string_proto_dict_slots = snapshot_dict_slots(code, string_proto);
        for (slot_opt, &is_len) in string_proto_dict_slots.iter_mut().zip(&is_length_ic) {
            if is_len {
                *slot_opt = None;
            }
        }
        let (inline_callees, sfi_inline_callees) = snapshot_inline_callees(
            context,
            &call_entries,
            &poly_call_entries,
            &fn_call_recv_entries,
            &ic_entries,
            super_meta.as_ref(),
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
        let (empty_array_shape, packed_array_shapes, array_literals) =
            snapshot_array_shapes(array_base_shape, array_proto, code);
        let (string_literals, string_literal_raws, string_literal_bytes) =
            snapshot_string_literals(context, code);
        let array_ctor_obj = context.intrinsics().constructors().array().constructor();
        let array_proto_obj = context.intrinsics().constructors().array().prototype();
        let string_proto_obj = context.intrinsics().constructors().string().prototype();
        let regexp_proto_obj = context.intrinsics().constructors().regexp().prototype();
        let map_ctor = context.intrinsics().constructors().map();
        let set_ctor = context.intrinsics().constructors().set();
        let map_proto_obj = map_ctor.prototype();
        let set_proto_obj = set_ctor.prototype();
        let fast_fns = boa_core::builtins::hooks::hooks().fast_builtin_fns;
        let array_push_fn = fast_fns
            .array_push
            .and_then(|fp| snapshot_builtin_method(&array_proto_obj, "push", fp));
        let array_pop_fn = fast_fns
            .array_pop
            .and_then(|fp| snapshot_builtin_method(&array_proto_obj, "pop", fp));
        let array_is_array_fn = fast_fns
            .array_is_array
            .and_then(|fp| snapshot_builtin_method(&array_ctor_obj, "isArray", fp));
        let regexp_exec_fn = fast_fns
            .regexp_exec
            .and_then(|fp| snapshot_builtin_method(&regexp_proto_obj, "exec", fp));
        let regexp_test_fn = fast_fns
            .regexp_test
            .and_then(|fp| snapshot_builtin_method(&regexp_proto_obj, "test", fp));
        let parse_float_fn = Some(
            boa_core::object::JsObject::from(context.intrinsics().objects().parse_float())
                .cell_ptr(),
        );
        let number_fn = Some(
            context
                .intrinsics()
                .constructors()
                .number()
                .constructor()
                .cell_ptr(),
        );
        let is_nan_fn = Some(
            boa_core::object::JsObject::from(context.intrinsics().objects().is_nan()).cell_ptr(),
        );
        let string_char_code_at_fn = fast_fns
            .string_char_code_at
            .and_then(|fp| snapshot_builtin_method(&string_proto_obj, "charCodeAt", fp));
        let string_starts_with_fn = fast_fns
            .string_starts_with
            .and_then(|fp| snapshot_builtin_method(&string_proto_obj, "startsWith", fp));
        let string_ends_with_fn = fast_fns
            .string_ends_with
            .and_then(|fp| snapshot_builtin_method(&string_proto_obj, "endsWith", fp));
        let string_slice_fn = fast_fns
            .string_slice
            .and_then(|fp| snapshot_builtin_method(&string_proto_obj, "slice", fp));
        let string_index_of_fn = fast_fns
            .string_index_of
            .and_then(|fp| snapshot_builtin_method(&string_proto_obj, "indexOf", fp));
        let string_includes_fn = fast_fns
            .string_includes
            .and_then(|fp| snapshot_builtin_method(&string_proto_obj, "includes", fp));
        let map_get_fn = fast_fns
            .map_get
            .and_then(|fp| snapshot_builtin_method(&map_proto_obj, "get", fp));
        let map_set_fn = fast_fns
            .map_set
            .and_then(|fp| snapshot_builtin_method(&map_proto_obj, "set", fp));
        let map_has_fn = fast_fns
            .map_has
            .and_then(|fp| snapshot_builtin_method(&map_proto_obj, "has", fp));
        let map_delete_fn = fast_fns
            .map_delete
            .and_then(|fp| snapshot_builtin_method(&map_proto_obj, "delete", fp));
        let set_add_fn = fast_fns
            .set_add
            .and_then(|fp| snapshot_builtin_method(&set_proto_obj, "add", fp));
        let set_has_fn = fast_fns
            .set_has
            .and_then(|fp| snapshot_builtin_method(&set_proto_obj, "has", fp));
        let set_delete_fn = fast_fns
            .set_delete
            .and_then(|fp| snapshot_builtin_method(&set_proto_obj, "delete", fp));
        let weak_map_proto_obj = context.intrinsics().constructors().weak_map().prototype();
        let weak_map_get_fn = fast_fns
            .weak_map_get
            .and_then(|fp| snapshot_builtin_method(&weak_map_proto_obj, "get", fp));
        let weak_map_set_fn = fast_fns
            .weak_map_set
            .and_then(|fp| snapshot_builtin_method(&weak_map_proto_obj, "set", fp));
        let weak_map_has_fn = fast_fns
            .weak_map_has
            .and_then(|fp| snapshot_builtin_method(&weak_map_proto_obj, "has", fp));
        let weak_map_delete_fn = fast_fns
            .weak_map_delete
            .and_then(|fp| snapshot_builtin_method(&weak_map_proto_obj, "delete", fp));
        let reflect_obj = context.intrinsics().objects().reflect();
        let reflect_get_fn = fast_fns
            .reflect_get
            .and_then(|fp| snapshot_builtin_method(&reflect_obj, "get", fp));
        let object_ctor = context.intrinsics().constructors().object();
        let object_proto_obj = object_ctor.prototype();
        let object_ctor_obj = object_ctor.constructor();
        let object_has_own_property_fn = fast_fns
            .object_has_own_property
            .and_then(|fp| snapshot_builtin_method(&object_proto_obj, "hasOwnProperty", fp));
        let object_has_own_fn = fast_fns
            .object_has_own
            .and_then(|fp| snapshot_builtin_method(&object_ctor_obj, "hasOwn", fp));
        let map_ctor_fn = Some(map_ctor.constructor().cell_ptr());
        let set_ctor_fn = Some(set_ctor.constructor().cell_ptr());
        let math_fns = snapshot_math_fns(context);
        let map_base_shape = context
            .root_shape
            .for_type::<OrderedMap<JsValue>>()
            .cell_ptr();
        // SAFETY: `map_base_shape` is a live `ShapeCell` under no-GC.
        let map_default_shape = unsafe { ShapeCell::from_cell(map_base_shape) }
            .lookup_prototype_transition(Some(map_proto_obj.cell_ptr()));
        let uses_string_char = ic_entries
            .iter()
            .any(|p| matches!(p, IcPlan::Mono(MonoIc::StringChar)))
            || call_entries
                .iter()
                .any(|&(_, t)| t.is_some() && t == string_char_code_at_fn);
        if uses_string_char {
            let _ = context.perm_latin1_char_table();
        }
        let (fallback_named_get_ic, fallback_named_set_ic) =
            snapshot_named_ic_fallbacks(code, &ic_entries);
        let deopt_count = code.sfi.get().map_or(0, |s| {
            boa_core::vm::sfi::SharedFunctionInfo::from_cell(s).deopt_count()
        });
        Self {
            deopt_count,
            invocation_count,
            profiler_ticks,
            fb_bits,
            ic_entries,
            fallback_named_get_ic,
            fallback_named_set_ic,
            call_entries,
            poly_call_entries,
            fn_call_recv_entries,
            global_object,
            global_dict_slots,
            builtin_dict_slots,
            proto_dict_slots,
            array_shapes,
            array_proto,
            array_proto_dict_slots,
            string_proto,
            string_proto_dict_slots,
            global_env_len,
            global_env_validity,
            self_fn,
            math_fns,
            array_push_fn,
            array_pop_fn,
            array_is_array_fn,
            function_call_fn,
            regexp_exec_fn,
            regexp_test_fn,
            parse_float_fn,
            number_fn,
            is_nan_fn,
            string_char_code_at_fn,
            string_starts_with_fn,
            string_ends_with_fn,
            string_slice_fn,
            string_index_of_fn,
            string_includes_fn,
            map_ctor_fn,
            map_default_shape,
            set_ctor_fn,
            map_get_fn,
            map_set_fn,
            map_has_fn,
            map_delete_fn,
            set_add_fn,
            set_has_fn,
            set_delete_fn,
            weak_map_get_fn,
            weak_map_set_fn,
            weak_map_has_fn,
            weak_map_delete_fn,
            reflect_get_fn,
            object_has_own_property_fn,
            object_has_own_fn,
            bindings,
            string_literals,
            string_literal_raws,
            string_literal_bytes,
            empty_obj_shape,
            object_literal_shapes,
            empty_array_shape,
            packed_array_shapes,
            array_literals,
            is_length_ic,
            ic_names,
            super_meta,
            inline_callees,
            sfi_inline_callees,
            inline_ctors,
        }
    }
}

fn snapshot_named_ic_fallbacks(
    code: &CodeBlock,
    ic_entries: &[IcPlan],
) -> (Vec<Option<MonoIc>>, Vec<Option<MonoIc>>) {
    use boa_core::vm::opcode::Instruction;
    let mut get_by_name: FxHashMap<JsString, Option<MonoIc>> = FxHashMap::default();
    let mut set_by_name: FxHashMap<JsString, Option<MonoIc>> = FxHashMap::default();
    let record = |map: &mut FxHashMap<JsString, Option<MonoIc>>, name: &JsString, ic: MonoIc| {
        map.entry(name.clone())
            .and_modify(|slot| {
                if *slot != Some(ic) {
                    *slot = None;
                }
            })
            .or_insert(Some(ic));
    };
    let bytes = &code.bytecode.bytes;
    let mut pc = 0usize;
    while pc < bytes.len() {
        let (instr, next_pc) = code.bytecode.next_instruction(pc);
        match instr {
            Instruction::GetPropertyByName { ic_index, slot, .. }
            | Instruction::GetLengthProperty { ic_index, slot, .. } => {
                if let Some(name) = code.ic.get(usize::from(ic_index))
                    && let Some(IcPlan::Mono(
                        ic @ (MonoIc::OwnFixedLoad { .. }
                        | MonoIc::OwnDynamicLoad { .. }
                        | MonoIc::ArrayLength
                        | MonoIc::StringLength),
                    )) = ic_entries.get(usize::from(slot))
                {
                    record(&mut get_by_name, name, *ic);
                }
            }
            Instruction::SetPropertyByName { ic_index, slot, .. } => {
                if let Some(name) = code.ic.get(usize::from(ic_index))
                    && let Some(IcPlan::Mono(
                        ic @ (MonoIc::OwnFixedStore { .. } | MonoIc::OwnDynamicStore { .. }),
                    )) = ic_entries.get(usize::from(slot))
                {
                    record(&mut set_by_name, name, *ic);
                }
            }
            _ => {}
        }
        pc = next_pc;
    }
    let get_out = code
        .ic
        .iter()
        .map(|name| get_by_name.get(name).copied().flatten())
        .collect();
    let set_out = code
        .ic
        .iter()
        .map(|name| set_by_name.get(name).copied().flatten())
        .collect();
    (get_out, set_out)
}

fn snapshot_bindings(
    context: &Context,
    code: &CodeBlock,
    depth: u8,
    callee_env_cell: Option<CellPtr>,
    binding_fn: Option<CellPtr>,
    sfi_mode: bool,
) -> Vec<BindingMeta> {
    const MAX_PARENT_HOPS: u8 = 8;
    let env = context.vm.frame().realm.environment();
    let global_env = (!env.poisoned()).then(|| env.kind().as_global()).flatten();
    let frame_envs = &context.vm.frame().environments;
    let active_frame_fn = context
        .vm
        .frames
        .last()
        .filter(|f| f.function_index() < context.vm.stack.len())
        .and_then(|f| context.vm.stack.get_function(f))
        .map(|o| o.cell_ptr());
    // When compiling an off-frame closure synchronously (e.g. `compile_callee_t2_sync` from a
    // native builtin), `depth == 0` but `context.vm.frame()` belongs to the outer caller, so
    // lexical stack bindings must be inspected from `binding_fn`'s own captured environments.
    let off_frame_fn = if depth == 0 {
        binding_fn.filter(|&f| active_frame_fn != Some(f))
    } else {
        None
    };

    // Choose the deepest live `ContextCell`-backed stack environment referenced by `code.bindings`
    // as `base_env_idx` so outer stack scopes are reached via `ContextHeader::parent` hops.
    let base_env_idx = if depth == 0 {
        if let Some(fn_cell) = off_frame_fn {
            code.bindings
                .iter()
                .filter_map(|b| match b.scope() {
                    BindingLocatorScope::Stack(idx) => {
                        boa_core::object::cell::with_cell_function_declarative_env(
                            fn_cell,
                            idx,
                            |decl| {
                                (!decl.poisoned() && decl.context_cell().is_some()).then_some(idx)
                            },
                        )
                        .flatten()
                    }
                    _ => None,
                })
                .max()
        } else {
            code.bindings
                .iter()
                .filter_map(|b| match b.scope() {
                    BindingLocatorScope::Stack(idx) => {
                        let decl = frame_envs.get(idx as usize)?.as_declarative()?;
                        (!decl.poisoned() && decl.context_cell().is_some()).then_some(idx)
                    }
                    _ => None,
                })
                .max()
        }
    } else {
        None
    };
    let base_ctx = if depth == 0 {
        if let Some(fn_cell) = off_frame_fn {
            base_env_idx.and_then(|idx| {
                boa_core::object::cell::with_cell_function_declarative_env(fn_cell, idx, |d| {
                    d.context_cell()
                })
                .flatten()
            })
        } else {
            base_env_idx.and_then(|idx| {
                frame_envs
                    .get(idx as usize)
                    .and_then(|e| e.as_declarative())
                    .and_then(|d| d.context_cell())
            })
        }
    } else {
        callee_env_cell
    };
    let find_hops = |target_ctx: CellPtr| -> Option<u8> {
        let mut cur = base_ctx?;
        for hops in 0..=MAX_PARENT_HOPS {
            if cur == target_ctx {
                return Some(hops);
            }
            // SAFETY: `cur` is a live `ContextCell` reachable from the active frame under no-GC.
            cur = unsafe { boa_core::environments::context_cell::context_cell_parent(cur) }?;
        }
        None
    };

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
            BindingLocatorScope::Stack(env_idx) => {
                let slot_idx = b.binding_index();
                let eval_decl = |decl: Option<
                    &boa_core::heap::HeapBox<boa_core::environments::DeclarativeEnvironment>,
                >| {
                    if let Some(decl) = decl
                        && let Some(mod_env) = decl.kind().as_module()
                    {
                        if decl.poisoned() {
                            return BindingMeta::Other;
                        }
                        if !sfi_mode
                            && let Some((raw, validity)) = mod_env.const_slot_snapshot(slot_idx)
                            && let Some(val) = global_const_val_from_raw(raw)
                        {
                            return BindingMeta::GlobalConst { val, validity };
                        }
                        return BindingMeta::ModuleDeclarative {
                            env_cell: decl.cell_ptr(),
                            slot_idx,
                        };
                    }
                    let (resolved_env_idx, parent_hops) = if depth == 0 {
                        if let (Some(base_idx), Some(t_ctx)) =
                            (base_env_idx, decl.and_then(|d| d.context_cell()))
                        {
                            let Some(hops) = find_hops(t_ctx) else {
                                return BindingMeta::Other;
                            };
                            (base_idx, hops)
                        } else {
                            (env_idx, 0)
                        }
                    } else {
                        (env_idx, 0)
                    };
                    let allow_stack_const = !sfi_mode
                        && (depth > 0
                            || code.sfi.get().is_none_or(|sfi| {
                                boa_core::vm::sfi::SharedFunctionInfo::from_cell(sfi).deopt_count()
                                    == 0
                            }));
                    if allow_stack_const
                        && let Some(decl) = decl
                        && !decl.poisoned()
                        && let Some(func_env) = decl.kind().as_function()
                        && let Some((raw, validity)) = func_env.const_slot_snapshot(slot_idx)
                        && let Some(val @ GlobalConstVal::Object(_)) =
                            global_const_val_from_raw(raw)
                    {
                        return BindingMeta::StackConst {
                            env_idx: resolved_env_idx,
                            parent_hops,
                            expected_ctx: func_env.context_cell(),
                            val,
                            validity,
                        };
                    }
                    let is_lexical = decl.is_some_and(|d| d.is_lexical());
                    let can_store = decl.is_some_and(|d| {
                        !d.poisoned()
                            && !d.is_deleted_binding(slot_idx)
                            && (is_lexical || d.is_function())
                    });
                    let mutated_ctx = if !sfi_mode && can_store && !is_lexical {
                        decl.and_then(|d| d.kind().as_function())
                            .filter(|f| f.is_slot_mutated(slot_idx))
                            .map(|f| f.context_cell())
                    } else {
                        None
                    };
                    BindingMeta::StackDeclarative {
                        env_idx: resolved_env_idx,
                        parent_hops,
                        slot_idx,
                        is_lexical,
                        can_store,
                        mutated_ctx,
                    }
                };
                if let Some(fn_cell) = off_frame_fn {
                    boa_core::object::cell::with_cell_function_declarative_env(
                        fn_cell,
                        env_idx,
                        |d| eval_decl(Some(d)),
                    )
                    .unwrap_or(BindingMeta::Other)
                } else if depth == 0 {
                    let target_decl = frame_envs
                        .get(env_idx as usize)
                        .and_then(|e| e.as_declarative());
                    eval_decl(target_decl)
                } else if let Some(fn_cell) = binding_fn
                    && let Some(meta) = boa_core::object::cell::with_cell_function_declarative_env(
                        fn_cell,
                        env_idx,
                        |d| eval_decl(Some(d)),
                    )
                {
                    meta
                } else {
                    let target_decl = callee_env_cell.and_then(|target_ctx| {
                        (0..frame_envs.len()).find_map(|i| {
                            let d = frame_envs.get(i).and_then(|e| e.as_declarative())?;
                            (d.context_cell() == Some(target_ctx)).then_some(d)
                        })
                    });
                    eval_decl(target_decl)
                }
            }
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

pub(super) fn raw_const_type_set(raw: RawValue) -> TypeSet {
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

fn snapshot_super_meta(code: &CodeBlock, func: CellPtr) -> Option<SuperMeta> {
    let home_obj = cell_function_home_object_ptr(func)?;
    let home_shape = cell_shape_ptr(home_obj);
    // SAFETY: `home_shape` is a live `ShapeCell` under no-GC.
    let super_proto = unsafe { ShapeCell::from_cell(home_shape) }.prototype_ptr()?;
    let slots = code
        .ic
        .iter()
        .map(|name| resolve_super_prop_slot(super_proto, name))
        .collect();
    Some(SuperMeta {
        func,
        home_obj,
        home_shape,
        super_proto,
        slots,
    })
}

fn resolve_super_prop_slot(super_proto: CellPtr, name: &JsString) -> Option<SuperPropSlot> {
    let key = PropertyKey::String(name.clone());
    let mut missing_guards = Vec::new();
    let mut cur = Some(super_proto);
    for _ in 0..4 {
        let obj = cur?;
        let shape = cell_shape_ptr(obj);
        // SAFETY: `shape` is a live `ShapeCell` under no-GC.
        let sc = unsafe { ShapeCell::from_cell(shape) };
        if sc.is_dictionary() {
            let dict = cell_header(obj).slots_ptr()?;
            if sc.descriptors_ptr() != Some(dict) {
                return None;
            }
            let nd = NameDictionary::from_cell(dict);
            if let Some(found) = nd.lookup(&key) {
                let (version, value_offset) = nd.jit_data_slot_layout(&key)?;
                let known_fn = nd
                    .get_entry(found.index)
                    .and_then(|(_, tv)| tv.as_cell_ptr())
                    .filter(|&c| cell_is_function(c));
                return Some(SuperPropSlot {
                    missing_guards,
                    holder: obj,
                    slot: SuperSlotLoc::Dict(DictSlot {
                        shape,
                        dict,
                        version,
                        value_offset,
                    }),
                    known_fn,
                });
            }
            missing_guards.push((obj, shape, Some((dict, nd.version()))));
        } else {
            if let Some(details) = sc.lookup(&key) {
                if details.kind != PropertyKind::Data {
                    return None;
                }
                let (slot, known_fn) = match details.location {
                    SlotLocation::InObject(slot_index) => {
                        let idx = u32::from(slot_index);
                        (
                            SuperSlotLoc::InObject {
                                shape,
                                slot_index: idx,
                            },
                            read_proto_load_fn(obj, idx, true),
                        )
                    }
                    SlotLocation::OutOfObject(dynamic_index) => (
                        SuperSlotLoc::OutOfObject {
                            shape,
                            dynamic_index,
                        },
                        read_proto_load_fn(obj, dynamic_index, false),
                    ),
                };
                return Some(SuperPropSlot {
                    missing_guards,
                    holder: obj,
                    slot,
                    known_fn,
                });
            }
            missing_guards.push((obj, shape, None));
        }
        cur = sc.prototype_ptr();
    }
    None
}

#[allow(clippy::too_many_arguments)]
fn snapshot_inline_callees(
    context: &mut Context,
    call_entries: &[(u8, Option<CellPtr>)],
    poly_call_entries: &[Vec<CellPtr>],
    fn_call_recv_entries: &[(u8, Vec<CellPtr>)],
    ic_entries: &[IcPlan],
    super_meta: Option<&SuperMeta>,
    self_fn: Option<CellPtr>,
    global_object: CellPtr,
    depth: u8,
    warm_for_cold_deopt: bool,
) -> (
    FxHashMap<usize, InlineCallee>,
    FxHashMap<usize, InlineCallee>,
) {
    let mut map = FxHashMap::default();
    let mut sfi_map = FxHashMap::default();
    let mut try_add = |context: &mut Context, target: CellPtr| {
        if self_fn == Some(target) || map.contains_key(&target.addr()) {
            return;
        }
        if let Some(callee) =
            snapshot_inline_callee(context, target, global_object, depth, warm_for_cold_deopt)
        {
            map.insert(target.addr(), callee);
        }
    };
    if let Some(meta) = super_meta {
        for slot in meta.slots.iter().flatten() {
            if let Some(fn_cell) = slot.known_fn {
                try_add(context, fn_cell);
            }
        }
    }
    let self_sfi = self_fn.and_then(boa_core::object::cell::cell_function_sfi);
    for &(cstate, ctarget) in call_entries {
        if cstate == call_state::MONOMORPHIC_FN
            && let Some(target) = ctarget
        {
            try_add(context, target);
        } else if cstate == call_state::MONOMORPHIC_SFI
            && let Some(example) = ctarget
            && !sfi_map.contains_key(&example.addr())
            && boa_core::object::cell::cell_function_sfi(example) != self_sfi
            && let Some(callee) = snapshot_inline_callee_sfi(
                context,
                example,
                global_object,
                depth,
                warm_for_cold_deopt,
            )
        {
            sfi_map.insert(example.addr(), callee);
        }
    }
    for targets in poly_call_entries {
        for &example in targets {
            if !sfi_map.contains_key(&example.addr())
                && boa_core::object::cell::cell_function_sfi(example) != self_sfi
                && let Some(callee) = snapshot_inline_callee_sfi(
                    context,
                    example,
                    global_object,
                    depth,
                    warm_for_cold_deopt,
                )
            {
                sfi_map.insert(example.addr(), callee);
            }
        }
    }
    for (rstate, targets) in fn_call_recv_entries {
        match *rstate {
            call_state::MONOMORPHIC_FN => {
                if let Some(&target) = targets.first() {
                    try_add(context, target);
                }
            }
            call_state::MONOMORPHIC_SFI | call_state::POLYMORPHIC => {
                for &example in targets {
                    if !sfi_map.contains_key(&example.addr())
                        && boa_core::object::cell::cell_function_sfi(example) != self_sfi
                        && let Some(callee) = snapshot_inline_callee_sfi(
                            context,
                            example,
                            global_object,
                            depth,
                            warm_for_cold_deopt,
                        )
                    {
                        sfi_map.insert(example.addr(), callee);
                    }
                }
            }
            _ => {}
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
                    try_add(context, fn_cell);
                }
            }
            IcPlan::Poly(entries) | IcPlan::MegaPoly(entries) => {
                for entry in entries {
                    if let MonoIc::ProtoLoad {
                        holder,
                        slot_index,
                        in_object,
                        ..
                    } = *entry
                        && let Some(fn_cell) = read_proto_load_fn(holder, slot_index, in_object)
                    {
                        try_add(context, fn_cell);
                    }
                }
            }
            IcPlan::Mono(_) => {}
        }
    }
    (map, sfi_map)
}

fn snapshot_inline_ctors(
    context: &mut Context,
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

type ArrayShapesSnapshot = (
    Option<CellPtr>,
    [Option<CellPtr>; 3],
    Vec<Option<(CellPtr, CellPtr, u32)>>,
);

fn snapshot_array_shapes(
    array_base_shape: CellPtr,
    array_proto: CellPtr,
    code: &CodeBlock,
) -> ArrayShapesSnapshot {
    let empty_shape = snapshot_array_shape_valid(array_base_shape);
    let packed_shapes = if let Some(base) = empty_shape {
        // SAFETY: `base` is a live `ShapeCell` under no-GC.
        let sc = unsafe { ShapeCell::from_cell(base) };
        [
            sc.lookup_elements_kind_transition(ElementsKind::PackedInt32)
                .and_then(snapshot_array_shape_valid),
            sc.lookup_elements_kind_transition(ElementsKind::PackedNumber)
                .and_then(snapshot_array_shape_valid),
            sc.lookup_elements_kind_transition(ElementsKind::PackedAny)
                .and_then(snapshot_array_shape_valid),
        ]
    } else {
        [None, None, None]
    };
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
    (empty_shape, packed_shapes, literals)
}

fn snapshot_string_literals(
    context: &mut Context,
    code: &CodeBlock,
) -> (
    Vec<Option<JsString>>,
    Vec<Option<RawValue>>,
    Vec<Option<u8>>,
) {
    let mut lits = Vec::with_capacity(code.constants.len());
    let mut raws = Vec::with_capacity(code.constants.len());
    let mut bytes_out = Vec::with_capacity(code.constants.len());
    for c in &code.constants {
        if let Constant::String(s) = c {
            let perm = context.intern_perm_latin1_string(s);
            let single_byte = perm.and_then(|_| {
                let js_str = s.as_str();
                let b = js_str.as_latin1()?;
                (b.len() == 1).then(|| b[0])
            });
            lits.push(Some(s.clone()));
            raws.push(perm);
            bytes_out.push(single_byte);
        } else {
            lits.push(None);
            raws.push(None);
            bytes_out.push(None);
        }
    }
    (lits, raws, bytes_out)
}

fn snapshot_builtin_method(
    proto: &boa_core::object::JsObject,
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

/// Snapshots dictionary-mode data properties on hot global namespace/constructor builtins
/// (`Math`, `Reflect`, `Object`) so calls like `Math.floor`, `Reflect.get`, `Object.keys` hit
/// fast dictionary loads instead of colliding with `Map.prototype.get` or stalling on `NeedsFeedback`.
fn snapshot_builtin_obj_dict_slots(context: &Context, code: &CodeBlock) -> Vec<Vec<DictSlot>> {
    let ctors = context.intrinsics().constructors();
    let objs = [
        context.intrinsics().objects().math().cell_ptr(),
        context.intrinsics().objects().reflect().cell_ptr(),
        ctors.object().constructor().cell_ptr(),
        ctors.array().constructor().cell_ptr(),
        ctors.number().constructor().cell_ptr(),
    ];
    let mut merged: Vec<Vec<DictSlot>> = vec![Vec::new(); code.ic.len()];
    for obj in objs {
        for (idx, dslot_opt) in snapshot_dict_slots(code, obj).into_iter().enumerate() {
            if let Some(dslot) = dslot_opt {
                merged[idx].push(dslot);
            }
        }
    }
    merged
}

/// Snapshots dictionary-mode data properties inherited from builtin prototypes (`RegExp`, `Map`,
/// `Set`, `WeakMap`, `WeakSet`, and materialized concrete `TypedArray` subclasses via
/// `%TypedArray%.prototype`).
fn snapshot_builtin_proto_dict_slots(
    context: &Context,
    code: &CodeBlock,
) -> Vec<Vec<ProtoDictEntry>> {
    let mut pairs: Vec<(CellPtr, CellPtr)> = Vec::with_capacity(8);
    let templates = context.intrinsics().templates();
    let rx_shape = templates.regexp().shape().cell_ptr();
    let rx_proto = context
        .intrinsics()
        .constructors()
        .regexp()
        .prototype()
        .cell_ptr();
    pairs.push((rx_shape, rx_proto));

    let fn_proto = context
        .intrinsics()
        .constructors()
        .function()
        .prototype()
        .cell_ptr();
    pairs.push((templates.function().shape().cell_ptr(), fn_proto));
    pairs.push((
        templates.function_with_prototype().shape().cell_ptr(),
        fn_proto,
    ));
    pairs.push((templates.native_function().shape().cell_ptr(), fn_proto));

    let map_proto = context
        .intrinsics()
        .constructors()
        .map()
        .prototype()
        .cell_ptr();
    let map_base = context
        .root_shape
        .for_type::<OrderedMap<JsValue>>()
        .cell_ptr();
    // SAFETY: `map_base` is a live root `ShapeCell` under no-GC.
    if let Some(map_shape) =
        unsafe { ShapeCell::from_cell(map_base) }.lookup_prototype_transition(Some(map_proto))
    {
        pairs.push((map_shape, map_proto));
    }

    let set_proto = context
        .intrinsics()
        .constructors()
        .set()
        .prototype()
        .cell_ptr();
    let set_base = context.root_shape.for_type::<OrderedSet>().cell_ptr();
    // SAFETY: `set_base` is a live root `ShapeCell` under no-GC.
    if let Some(set_shape) =
        unsafe { ShapeCell::from_cell(set_base) }.lookup_prototype_transition(Some(set_proto))
    {
        pairs.push((set_shape, set_proto));
    }

    let weak_map_proto = context
        .intrinsics()
        .constructors()
        .weak_map()
        .prototype()
        .cell_ptr();
    let weak_map_base = context.root_shape.for_type::<NativeWeakMap>().cell_ptr();
    // SAFETY: `weak_map_base` is a live root `ShapeCell` under no-GC.
    if let Some(weak_map_shape) = unsafe { ShapeCell::from_cell(weak_map_base) }
        .lookup_prototype_transition(Some(weak_map_proto))
    {
        pairs.push((weak_map_shape, weak_map_proto));
    }

    let weak_set_proto = context
        .intrinsics()
        .constructors()
        .weak_set()
        .prototype()
        .cell_ptr();
    let weak_set_base = context.root_shape.for_type::<NativeWeakSet>().cell_ptr();
    // SAFETY: `weak_set_base` is a live root `ShapeCell` under no-GC.
    if let Some(weak_set_shape) = unsafe { ShapeCell::from_cell(weak_set_base) }
        .lookup_prototype_transition(Some(weak_set_proto))
    {
        pairs.push((weak_set_shape, weak_set_proto));
    }

    let mut merged: Vec<Vec<ProtoDictEntry>> = vec![Vec::new(); code.ic.len()];
    for (shape, proto) in pairs {
        for (idx, dslot_opt) in snapshot_proto_dict_slots(code, shape, proto)
            .into_iter()
            .enumerate()
        {
            if let Some(dslot) = dslot_opt {
                merged[idx].push(ProtoDictEntry {
                    inst_shape: shape,
                    mid_guard: None,
                    holder_proto: proto,
                    dslot,
                });
            }
        }
    }
    snapshot_typed_array_proto_dict_slots(context, code, &mut merged);
    merged
}

fn snapshot_typed_array_proto_dict_slots(
    context: &Context,
    code: &CodeBlock,
    merged: &mut [Vec<ProtoDictEntry>],
) {
    const KINDS: &[TypedArrayKind] = &[
        TypedArrayKind::Int8,
        TypedArrayKind::Uint8,
        TypedArrayKind::Uint8Clamped,
        TypedArrayKind::Int16,
        TypedArrayKind::Uint16,
        TypedArrayKind::Int32,
        TypedArrayKind::Uint32,
        TypedArrayKind::BigInt64,
        TypedArrayKind::BigUint64,
        #[cfg(feature = "float16")]
        TypedArrayKind::Float16,
        TypedArrayKind::Float32,
        TypedArrayKind::Float64,
    ];
    let ctors = context.intrinsics().constructors();
    let ta_proto = ctors.typed_array().prototype().cell_ptr();
    let ta_proto_shape = cell_shape_ptr(ta_proto);
    if !ShapeView::from_cell(ta_proto_shape).is_unique() {
        return;
    }
    let Some(ta_dict) = cell_header(ta_proto).slots_ptr() else {
        return;
    };
    let ta_base = context.root_shape.for_type::<TypedArray>().cell_ptr();
    let mut ta_slots: Option<Vec<Option<DictSlot>>> = None;

    for &kind in KINDS {
        let mid_proto = (kind.standard_constructor())(ctors).prototype().cell_ptr();
        // SAFETY: `ta_base` and `ek_shape` are live `ShapeCell`s under no-GC.
        let Some(ek_shape) = unsafe { ShapeCell::from_cell(ta_base) }
            .lookup_elements_kind_transition(kind.to_elements_kind())
        else {
            continue;
        };
        // SAFETY: `ek_shape` is a live `ShapeCell` under no-GC.
        let Some(inst_shape) =
            unsafe { ShapeCell::from_cell(ek_shape) }.lookup_prototype_transition(Some(mid_proto))
        else {
            continue;
        };
        let inst_view = ShapeView::from_cell(inst_shape);
        if inst_view.is_unique() || inst_view.prototype_ptr() != Some(mid_proto) {
            continue;
        }
        let mid_shape = cell_shape_ptr(mid_proto);
        let mid_view = ShapeView::from_cell(mid_shape);
        if mid_view.prototype_ptr() != Some(ta_proto) {
            continue;
        }
        let mid_dict_opt = if mid_view.is_unique() {
            let Some(dict) = cell_header(mid_proto).slots_ptr() else {
                continue;
            };
            Some((dict, NameDictionary::from_cell(dict).version()))
        } else {
            None
        };

        let slots = ta_slots.get_or_insert_with(|| {
            code.ic
                .iter()
                .map(|name| {
                    let key = PropertyKey::String(name.clone());
                    let (version, value_offset) =
                        NameDictionary::from_cell(ta_dict).jit_data_slot_layout(&key)?;
                    Some(DictSlot {
                        shape: ta_proto_shape,
                        dict: ta_dict,
                        version,
                        value_offset,
                    })
                })
                .collect()
        });
        for (idx, (name, dslot_opt)) in code.ic.iter().zip(slots.iter().copied()).enumerate() {
            let Some(dslot) = dslot_opt else {
                continue;
            };
            let key = PropertyKey::String(name.clone());
            if inst_view.lookup(&key).is_some() {
                continue;
            }
            let shadowed = match mid_dict_opt {
                Some((dict, _)) => NameDictionary::from_cell(dict).lookup(&key).is_some(),
                None => mid_view.lookup(&key).is_some(),
            };
            if shadowed {
                continue;
            }
            merged[idx].push(ProtoDictEntry {
                inst_shape,
                mid_guard: Some((mid_proto, mid_shape, mid_dict_opt)),
                holder_proto: ta_proto,
                dslot,
            });
        }
    }
}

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
    // Order hot non-empty packed array shapes (`PackedAny`, `PackedInt32`, `PackedNumber`) first
    // so `for-of` shape dispatch hits on the first comparison for object/numeric arrays.
    shapes.sort_by_key(|&s| {
        // SAFETY: `s` is a live `ShapeCell` collected from the realm array template under no-GC.
        match unsafe { ShapeCell::from_cell(s) }.elements_kind {
            ElementsKind::PackedAny => 0u8,
            ElementsKind::PackedInt32 => 1,
            ElementsKind::PackedNumber => 2,
            ElementsKind::Empty => 3,
            ElementsKind::HoleyAny => 4,
            ElementsKind::HoleyInt32 => 5,
            ElementsKind::HoleyNumber => 6,
            _ => 7,
        }
    });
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
) -> (Vec<Option<DictSlot>>, Option<usize>, Option<CellPtr>) {
    let env = context.vm.frame().realm.environment();
    if env.poisoned() {
        return (Vec::new(), None, None);
    }
    let (env_len, env_validity) = env.kind().as_global().map_or((None, None), |g| {
        (
            Some(g.bindings().borrow().len()),
            g.bindings_len_validity_cell(),
        )
    });
    (
        snapshot_dict_slots(code, global_cell),
        env_len,
        env_validity,
    )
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

fn snapshot_ic_slot(
    context: &Context,
    fb: CellPtr,
    slot: u32,
    named_site: Option<(bool, &JsString)>,
) -> IcPlan {
    let state = FeedbackVector::ic_state(fb, slot);
    if state == FeedbackIcState::Uninitialized {
        return IcPlan::Mono(MonoIc::Uninitialized);
    }
    if state == FeedbackIcState::Megamorphic {
        if let Some((is_set, name)) = named_site {
            let live = context
                .vm
                .megamorphic_cache
                .collect_live_for_key(name, MAX_MEGA_POLY_SHAPES);
            if !live.is_empty() {
                let mut entries: Vec<MonoIc> = Vec::with_capacity(live.len());
                for (shape, hit, validity) in live {
                    if ShapeView::from_cell(shape).is_unique() {
                        continue;
                    }
                    let entry = if is_set {
                        match hit.kind {
                            boa_core::vm::cache_ir::MegamorphicKind::OwnFixed => {
                                Some(MonoIc::OwnFixedStore {
                                    shape,
                                    slot_index: hit.slot_index,
                                })
                            }
                            boa_core::vm::cache_ir::MegamorphicKind::OwnDynamic => {
                                Some(MonoIc::OwnDynamicStore {
                                    shape,
                                    dynamic_index: hit.slot_index,
                                })
                            }
                            boa_core::vm::cache_ir::MegamorphicKind::ProtoFixed
                            | boa_core::vm::cache_ir::MegamorphicKind::ProtoDynamic => None,
                        }
                    } else {
                        match hit.kind {
                            boa_core::vm::cache_ir::MegamorphicKind::OwnFixed => {
                                Some(MonoIc::OwnFixedLoad {
                                    shape,
                                    slot_index: hit.slot_index,
                                })
                            }
                            boa_core::vm::cache_ir::MegamorphicKind::OwnDynamic => {
                                Some(MonoIc::OwnDynamicLoad {
                                    shape,
                                    dynamic_index: hit.slot_index,
                                })
                            }
                            boa_core::vm::cache_ir::MegamorphicKind::ProtoFixed => hit
                                .holder
                                .zip(validity)
                                .map(|(holder, validity)| MonoIc::ProtoLoad {
                                    shape,
                                    validity,
                                    holder,
                                    slot_index: hit.slot_index,
                                    in_object: true,
                                }),
                            boa_core::vm::cache_ir::MegamorphicKind::ProtoDynamic => hit
                                .holder
                                .zip(validity)
                                .map(|(holder, validity)| MonoIc::ProtoLoad {
                                    shape,
                                    validity,
                                    holder,
                                    slot_index: hit.slot_index,
                                    in_object: false,
                                }),
                        }
                    };
                    if let Some(ic) = entry {
                        entries.push(ic);
                    }
                }
                if !entries.is_empty() {
                    return IcPlan::MegaPoly(entries);
                }
            }
        }
        return IcPlan::Mono(MonoIc::Unsupported);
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
            .and_then(boa_core::vm::cache_ir::StubFieldEntry::as_cell)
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
        FastStub::ProtoGetter {
            shape_field,
            validity_field,
            getter_field,
        } => match (
            cell_at(shape_field),
            cell_at(validity_field),
            cell_at(getter_field),
        ) {
            (Some(shape), Some(validity), Some(getter)) => MonoIc::ProtoGetter {
                shape,
                validity,
                getter,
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
        FastStub::StringChar => MonoIc::StringChar,
        FastStub::TypedArrayLengthSub {
            shape_field,
            validity_field,
        } => match (
            decode_typed_kind(stub.typed_kind),
            cell_at(shape_field),
            cell_at(validity_field),
        ) {
            (Some(kind), Some(shape), Some(validity)) => MonoIc::TypedArrayLength {
                kind,
                subclass: Some((shape, validity)),
            },
            _ => MonoIc::Unsupported,
        },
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
        IcKind::GetNamed => MonoIc::TypedArrayLength {
            kind,
            subclass: None,
        },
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
pub(super) const fn u32_off(v: usize) -> u32 {
    #[allow(clippy::cast_possible_truncation)]
    {
        v as u32
    }
}
