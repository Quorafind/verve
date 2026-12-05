//! Targeted unit tests for JIT v2 Phase J4-2:
//! - `SharedFunctionInfo` 48B fixed cell, closure sharing, and lazy compilation update
//! - Flat 80B prefix `FunctionObjectCell` ABI offsets and native-function separation
//! - `initial_shape` and `home_object` moving-GC + zeal safety
//! - Variable-length `RefCell`-free `ContextCell` (TDZ `HOLE`, RC leaf release, write barrier,
//!   moving-GC relocation, parent chain, and direct `eval` dynamic growth).

use core::cell::Cell;

use boa_heap::{Heap, RawValue, Visitor, raw_value_slot_ref};
use boa_jit_abi::{
    CONTEXT_FLAGS_OFFSET, CONTEXT_LENGTH_OFFSET, CONTEXT_PARENT_OFFSET, CONTEXT_SLOTS_OFFSET,
    FUNCTION_CONTEXT_OFFSET, FUNCTION_ENTRY_OFFSET, FUNCTION_FEEDBACK_CELL_OFFSET,
    FUNCTION_HOME_OBJECT_OFFSET, FUNCTION_INITIAL_SHAPE_OFFSET, FUNCTION_SFI_OFFSET, FunctionKind,
    SFI_BYTECODE_OFFSET, SFI_EXPECTED_PROPERTIES_OFFSET, SFI_FLAGS_OFFSET, SFI_FORMAL_COUNT_OFFSET,
    SFI_KIND_OFFSET, SFI_LENGTH_OFFSET, SFI_TIER_OFFSET, SfiFlags, TierState,
};
use boa_parser::Source;
use indoc::indoc;

use crate::{
    Context, JsBigInt, JsNativeErrorKind, JsSymbol, JsValue,
    builtins::function::OrdinaryFunction,
    environments::ContextCellHandle,
    heap::TracedValue,
    js_string,
    native_function::{NativeFunction, NativeFunctionObject},
    object::{
        FunctionObjectBuilder,
        cell::{
            cell_function_context, cell_function_entry, cell_function_feedback_cell,
            cell_function_home_object, cell_function_initial_shape, cell_function_sfi,
            cell_is_function, cell_shape_ptr,
        },
        shape::{ShapeView, v2::TempRoot},
    },
    vm::SharedFunctionInfo,
};

fn eval(context: &mut Context, code: &str) -> JsValue {
    context
        .eval(Source::from_bytes(code))
        .expect("script should succeed")
}

/// Reads an 8-byte `u64` at `offset` from a live heap cell for ABI offset cross-checking.
unsafe fn read_u64_at(cell: boa_heap::CellPtr, offset: usize) -> u64 {
    // SAFETY: Caller guarantees `cell` is live and `offset` is an 8-byte aligned field.
    #[allow(clippy::cast_ptr_alignment)]
    unsafe {
        cell.as_ptr().add(offset).cast::<u64>().read()
    }
}

/// Reads a 2-byte `u16` at `offset` from a live heap cell for ABI offset cross-checking.
unsafe fn read_u16_at(cell: boa_heap::CellPtr, offset: usize) -> u16 {
    // SAFETY: Caller guarantees `cell` is live and `offset` is a 2-byte aligned field.
    #[allow(clippy::cast_ptr_alignment)]
    unsafe {
        cell.as_ptr().add(offset).cast::<u16>().read()
    }
}

/// Reads a 4-byte `u32` at `offset` from a live heap cell for ABI offset cross-checking.
unsafe fn read_u32_at(cell: boa_heap::CellPtr, offset: usize) -> u32 {
    // SAFETY: Caller guarantees `cell` is live and `offset` is a 4-byte aligned field.
    #[allow(clippy::cast_ptr_alignment)]
    unsafe {
        cell.as_ptr().add(offset).cast::<u32>().read()
    }
}

#[test]
fn function_object_cell_abi_offsets_and_native_separation() {
    let context = &mut Context::default();
    context.heap_mut().set_verify_on_gc(true);
    context.heap_mut().set_move_all(true);

    eval(
        context,
        indoc! {r#"
            function normalFn(a, b, c = 1) { return a + b + c; }
            const arrowFn = (x, y) => x + y;
            async function asyncFn(p) { return p; }
            function* genFn(q) { yield q; }
            async function* asyncGenFn(r) { yield r; }
            class Base {
                constructor(a) { this.a = a; }
                m() { return this.a; }
            }
            class Derived extends Base {
                constructor(a, b) { super(a); this.b = b; }
            }
        "#},
    );

    let cases: [(&str, FunctionKind, bool, u16, u16); 7] = [
        ("normalFn", FunctionKind::Normal, true, 2, 3),
        ("arrowFn", FunctionKind::Arrow, false, 2, 2),
        ("asyncFn", FunctionKind::Async, false, 1, 1),
        ("genFn", FunctionKind::Generator, false, 1, 1),
        ("asyncGenFn", FunctionKind::AsyncGenerator, false, 1, 1),
        ("Base", FunctionKind::BaseConstructor, true, 1, 1),
        ("Derived", FunctionKind::DerivedConstructor, true, 2, 2),
    ];

    for (expr, expected_kind, expected_ctor, expected_len, expected_formals) in cases {
        let obj = eval(context, expr).as_object().expect("function object");
        let cell = obj.cell_ptr();
        assert!(cell_is_function(cell), "{expr} must be FunctionObjectCell");
        assert!(obj.is::<OrdinaryFunction>());
        assert!(!obj.is::<NativeFunctionObject>());
        assert!(obj.is_callable());
        assert_eq!(obj.is_constructor(), expected_ctor, "{expr} is_constructor");

        let sfi_cell = cell_function_sfi(cell).expect("FunctionObjectCell::sfi must be populated");
        let expected_fc = cell_function_feedback_cell(cell).map_or(RawValue::NULL, |fc| {
            fc.to_raw_value().expect("feedback_cell raw")
        });
        assert_eq!(cell_function_entry(cell), 0);

        let expected_home = cell_function_home_object(cell).map_or(RawValue::NULL, |home| {
            home.cell_ptr().to_raw_value().expect("home raw")
        });
        if matches!(
            expected_kind,
            FunctionKind::BaseConstructor | FunctionKind::DerivedConstructor
        ) {
            assert_ne!(
                expected_home,
                RawValue::NULL,
                "{expr} class constructor has prototype as [[HomeObject]]"
            );
        } else {
            assert_eq!(
                expected_home,
                RawValue::NULL,
                "{expr} has no [[HomeObject]]"
            );
        }

        // Verify flat FunctionObjectCell prefix offsets against `boa_jit_abi`.
        // SAFETY: `cell` is a live `FunctionObjectCell` and no GC runs during these reads.
        unsafe {
            assert_eq!(
                RawValue::from_bits(read_u64_at(cell, FUNCTION_SFI_OFFSET)),
                sfi_cell.to_raw_value().expect("sfi raw")
            );
            assert_eq!(
                RawValue::from_bits(read_u64_at(cell, FUNCTION_FEEDBACK_CELL_OFFSET)),
                expected_fc
            );
            assert_eq!(read_u64_at(cell, FUNCTION_ENTRY_OFFSET), 0);
            assert_eq!(
                RawValue::from_bits(read_u64_at(cell, FUNCTION_INITIAL_SHAPE_OFFSET)),
                RawValue::NULL
            );
            assert_eq!(
                RawValue::from_bits(read_u64_at(cell, FUNCTION_HOME_OBJECT_OFFSET)),
                expected_home
            );
        }

        // Verify SharedFunctionInfo offsets and metadata against `boa_jit_abi`.
        let sfi = SharedFunctionInfo::from_cell(sfi_cell);
        assert_eq!(sfi.kind, expected_kind, "{expr} kind");
        assert_eq!(sfi.length, expected_len, "{expr} length");
        assert_eq!(sfi.formal_count, expected_formals, "{expr} formal_count");
        assert_eq!(sfi.tier.get(), TierState::Interpreted);
        assert_eq!(
            sfi.flags.get().contains(SfiFlags::HAS_PROTOTYPE_PROPERTY),
            expected_ctor
        );
        // SAFETY: `sfi_cell` is a live `SharedFunctionInfo` cell.
        unsafe {
            assert_eq!(
                RawValue::from_bits(read_u64_at(sfi_cell, SFI_BYTECODE_OFFSET)),
                sfi.bytecode.get()
            );
            assert_eq!(read_u16_at(sfi_cell, SFI_LENGTH_OFFSET), expected_len);
            assert_eq!(
                read_u16_at(sfi_cell, SFI_FORMAL_COUNT_OFFSET),
                expected_formals
            );
            assert_eq!(
                read_u16_at(sfi_cell, SFI_EXPECTED_PROPERTIES_OFFSET),
                sfi.expected_properties.get()
            );
            assert_eq!(
                sfi_cell.as_ptr().add(SFI_KIND_OFFSET).read(),
                expected_kind as u8
            );
            assert_eq!(
                sfi_cell.as_ptr().add(SFI_TIER_OFFSET).read(),
                TierState::Interpreted as u8
            );
            assert_eq!(
                read_u32_at(sfi_cell, SFI_FLAGS_OFFSET),
                sfi.flags.get().bits()
            );
        }
    }

    // Method kind check.
    let method_obj = eval(context, "Base.prototype.m")
        .as_object()
        .expect("method object");
    assert!(cell_is_function(method_obj.cell_ptr()));
    assert!(!method_obj.is_constructor());
    let method_sfi =
        SharedFunctionInfo::from_cell(cell_function_sfi(method_obj.cell_ptr()).expect("sfi"));
    assert_eq!(method_sfi.kind, FunctionKind::Method);

    // Native/builtin functions MUST remain `NativeObjectCell`, never `FunctionObjectCell`.
    for native_expr in [
        "Math.sin",
        "Object",
        "Array.prototype.push",
        "Function.prototype",
    ] {
        let native_obj = eval(context, native_expr)
            .as_object()
            .expect("native function");
        assert!(
            !cell_is_function(native_obj.cell_ptr()),
            "{native_expr} must NOT be FunctionObjectCell"
        );
        assert!(native_obj.is::<NativeFunctionObject>());
        assert!(!native_obj.is::<OrdinaryFunction>());
        assert!(native_obj.is_callable());
    }

    let realm = context.realm().clone();
    let custom_native = FunctionObjectBuilder::new(
        &realm,
        NativeFunction::from_fn_ptr(|_, _, _| Ok(JsValue::from(7))),
    )
    .name(js_string!("custom"))
    .length(1)
    .build_in(context.heap_mut());
    let custom_obj = crate::JsObject::from(custom_native);
    assert!(!cell_is_function(custom_obj.cell_ptr()));
    assert!(custom_obj.is::<NativeFunctionObject>());

    context.collect_heap();
    context
        .verify_heap()
        .expect("heap valid after function layout checks");
}

#[test]
fn closures_share_sfi_and_lazy_compilation_updates_bytecode_in_place() {
    let context = &mut Context::default();
    context.set_lazy_compile(true);
    context.heap_mut().set_verify_on_gc(true);
    context.heap_mut().set_move_all(true);
    context.heap_mut().set_zeal(Some(64));

    eval(
        context,
        indoc! {r#"
            function makeAdder(base) {
                return function add(x) {
                    return base + x;
                };
            }
            function other(x) { return x * 2; }
            var f1 = makeAdder(10);
            var f2 = makeAdder(20);
        "#},
    );

    let f1 = eval(context, "f1").as_object().expect("f1");
    let f2 = eval(context, "f2").as_object().expect("f2");
    let other = eval(context, "other").as_object().expect("other");

    let sfi1 = cell_function_sfi(f1.cell_ptr()).expect("f1 sfi");
    let sfi2 = cell_function_sfi(f2.cell_ptr()).expect("f2 sfi");
    let sfi_other = cell_function_sfi(other.cell_ptr()).expect("other sfi");
    assert_eq!(
        sfi1, sfi2,
        "closures of the same function literal share one SFI"
    );
    assert_ne!(
        sfi1, sfi_other,
        "distinct function literals use distinct SFIs"
    );

    // `add` is nested inside `makeAdder` so it starts lazily compiled.
    let sfi_root = TempRoot::new(sfi1);
    let sfi_before = SharedFunctionInfo::from_cell(sfi1);
    assert!(sfi_before.flags.get().contains(SfiFlags::IS_LAZY));
    assert!(
        f1.downcast_ref::<OrdinaryFunction>()
            .expect("f1")
            .codeblock()
            .is_lazy()
    );

    // Calling `f1` triggers lazy compilation and updates `sfi.bytecode` & `flags` in place.
    assert_eq!(eval(context, "f1(5)"), JsValue::from(15));
    let sfi1_after = cell_function_sfi(f1.cell_ptr()).expect("f1 sfi after call");
    let sfi2_after = cell_function_sfi(f2.cell_ptr()).expect("f2 sfi after call");
    assert_eq!(
        sfi1_after,
        sfi_root.cell_ptr(),
        "lazy compilation updates the existing SFI cell in place"
    );
    assert_eq!(sfi1_after, sfi2_after);
    let compiled_sfi = SharedFunctionInfo::from_cell(sfi1_after);
    assert!(!compiled_sfi.flags.get().contains(SfiFlags::IS_LAZY));
    let compiled_code = compiled_sfi
        .bytecode_cell()
        .expect("compiled bytecode cell");
    {
        let f1_fn = f1.downcast_ref::<OrdinaryFunction>().expect("f1");
        assert!(!f1_fn.codeblock().is_lazy());
        assert_eq!(compiled_code, f1_fn.code().cell_ptr());
    }

    // New closures created AFTER lazy compilation still share the exact same SFI.
    let f3 = eval(context, "var f3 = makeAdder(30); f3")
        .as_object()
        .expect("f3");
    assert_eq!(
        cell_function_sfi(f3.cell_ptr()),
        cell_function_sfi(f1.cell_ptr())
    );
    assert_eq!(eval(context, "f2(7)"), JsValue::from(27));
    assert_eq!(eval(context, "f3(9)"), JsValue::from(39));

    context.collect_heap();
    assert_eq!(
        cell_function_sfi(f1.cell_ptr()),
        cell_function_sfi(f3.cell_ptr())
    );
    context
        .verify_heap()
        .expect("heap valid after lazy SFI compilation and move_all GC");
}

#[test]
fn initial_shape_and_home_object_survive_moving_gc_and_zeal() {
    let context = &mut Context::default();
    context.heap_mut().set_verify_on_gc(true);
    context.heap_mut().set_move_all(true);
    context.heap_mut().set_zeal(Some(32));

    eval(
        context,
        indoc! {r#"
            function Vec2(x, y) {
                this.x = x;
                this.y = y;
            }
            var v1 = new Vec2(3, 4);
        "#},
    );
    let ctor = eval(context, "Vec2").as_object().expect("Vec2");
    assert!(cell_is_function(ctor.cell_ptr()));
    let init_shape_before =
        cell_function_initial_shape(ctor.cell_ptr()).expect("initial_shape populated");
    // SAFETY: `ctor` is a live `FunctionObjectCell` and `init_shape_before` was just read.
    unsafe {
        assert_eq!(
            RawValue::from_bits(read_u64_at(ctor.cell_ptr(), FUNCTION_INITIAL_SHAPE_OFFSET)),
            init_shape_before.to_raw_value().expect("shape raw")
        );
    }

    // Complete slack tracking (`7 -> 0`) under moving GC + zeal.
    eval(
        context,
        "var vLast; for (let i = 0; i < 7; i++) vLast = new Vec2(i, i * 2);",
    );
    context.collect_heap();
    let init_shape_after =
        cell_function_initial_shape(ctor.cell_ptr()).expect("initial_shape relocated");
    assert_ne!(init_shape_after, init_shape_before);
    let v_last = eval(context, "vLast").as_object().expect("vLast");
    assert_eq!(
        ShapeView::from_cell(cell_shape_ptr(v_last.cell_ptr())).inobject_capacity(),
        2
    );

    // HomeObject stored at `+72` must survive moving GC and drive `super` lookups.
    eval(
        context,
        indoc! {r#"
            class Animal {
                speak() { return 'animal:' + this.name; }
                get tag() { return 'A'; }
            }
            class Dog extends Animal {
                constructor(name) {
                    super();
                    this.name = name;
                }
                speak() { return super.speak() + ':woof:' + super.tag; }
            }
            var dog = new Dog('rex');
        "#},
    );
    let speak_fn = eval(context, "Dog.prototype.speak")
        .as_object()
        .expect("Dog.prototype.speak");
    let dog_proto = eval(context, "Dog.prototype")
        .as_object()
        .expect("Dog.prototype");
    let home = cell_function_home_object(speak_fn.cell_ptr()).expect("flat home_object");
    assert_eq!(home, dog_proto);
    assert_eq!(
        speak_fn
            .downcast_ref::<OrdinaryFunction>()
            .expect("OrdinaryFunction")
            .get_home_object(),
        Some(dog_proto.clone())
    );

    context.collect_heap();
    context.collect_heap();
    assert_eq!(
        cell_function_home_object(speak_fn.cell_ptr()),
        Some(dog_proto)
    );
    assert_eq!(
        eval(context, "dog.speak()"),
        JsValue::from(js_string!("animal:rex:woof:A"))
    );
    context
        .verify_heap()
        .expect("heap valid after initial_shape and home_object move_all GC");
}

#[test]
fn context_cell_slots_tdz_hole_rc_leaves_and_moving_gc() {
    let mut heap = Heap::new();
    heap.set_generational(true);
    heap.set_move_all(true);
    heap.set_verify_on_gc(true);

    let parent = ContextCellHandle::alloc_in(None, 2, &mut heap);
    assert_eq!(parent.len(), 2);
    assert_eq!(parent.parent(), None);
    assert_eq!(parent.get(0), None);
    assert_eq!(parent.get_raw(0), RawValue::HOLE);
    parent.set(0, JsValue::undefined());
    assert_eq!(parent.get(0), Some(JsValue::undefined()));
    assert_eq!(parent.get_raw(0), RawValue::UNDEFINED);

    // Child ContextCell chained to `parent`.
    let child = ContextCellHandle::alloc_in(Some(parent.cell_ptr()), 4, &mut heap);
    assert_eq!(child.len(), 4);
    assert_eq!(child.parent(), Some(parent.cell_ptr()));
    assert!(!child.is_poisoned());
    child.set_poisoned(true);
    assert!(child.is_poisoned());

    // Verify `ContextHeader` offsets against `boa_jit_abi`.
    // SAFETY: `child` is a live `ContextCell`.
    unsafe {
        let cell = child.cell_ptr();
        assert_eq!(
            RawValue::from_bits(read_u64_at(cell, CONTEXT_PARENT_OFFSET)),
            parent.cell_ptr().to_raw_value().expect("parent raw")
        );
        assert_eq!(read_u32_at(cell, CONTEXT_LENGTH_OFFSET), 4);
        assert_eq!(
            read_u32_at(cell, CONTEXT_FLAGS_OFFSET),
            boa_jit_abi::CONTEXT_FLAG_POISONED
        );
        assert_eq!(
            RawValue::from_bits(read_u64_at(cell, CONTEXT_SLOTS_OFFSET)),
            RawValue::HOLE
        );
    }

    // Store external RC leaves (`JsString`, `JsSymbol`, `JsBigInt`) + managed heap cell.
    let s1 = js_string!("context_cell_initial_string_payload");
    let s2 = js_string!("context_cell_replaced_string_payload");
    let sym = JsSymbol::new(Some(js_string!("ctx_sym"))).expect("symbol");
    let big = JsBigInt::from(987_654_321_098_765_432_i64);
    let obj_cell = heap.alloc_managed_raw(123u64);

    child.set_raw(0, TracedValue::from_string(s1));
    child.set_raw(0, TracedValue::from_string(s2.clone()));
    child.set_raw(1, TracedValue::from_symbol(sym.clone()));
    child.set_raw(2, TracedValue::from_bigint(big.clone()));
    child.set_raw(3, TracedValue::from_cell_ptr(obj_cell));

    // Grow `child` from 4 to 6 slots while preserving parent, flags, and live entries.
    assert!(child.grow_in(6, &mut heap));
    assert_eq!(child.len(), 6);
    assert!(child.is_poisoned());
    assert_eq!(child.get(4), None);
    assert_eq!(child.get(5), None);

    // Root only `child` so `parent` and `obj_cell` are reached purely through `ContextCell::trace`.
    let root = Cell::new(child.cell_ptr().to_raw_value().expect("child raw"));
    let mut rv = Visitor::new();
    rv.visit_raw_value_slot(raw_value_slot_ref(&root));

    let pre_gc_child = child.cell_ptr();
    let pre_gc_parent = child.parent().expect("parent");
    heap.collect_minor_with_roots_visitor(&rv);
    let moved_cell = boa_heap::cell_ptr_from_raw_value(root.get()).expect("child survived minor");
    assert_ne!(moved_cell, pre_gc_child);
    let moved = ContextCellHandle::from_cell_ptr(moved_cell);
    let moved_parent = moved.parent().expect("parent survived minor");
    assert_ne!(moved_parent, pre_gc_parent);
    assert_eq!(
        ContextCellHandle::from_cell_ptr(moved_parent).get(0),
        Some(JsValue::undefined())
    );
    assert_eq!(moved.get(0), Some(JsValue::from(s2.clone())));
    assert_eq!(moved.get(1), Some(JsValue::from(sym.clone())));
    assert_eq!(moved.get(2), Some(JsValue::from(big.clone())));

    // Full GC promotes `moved` to old space; storing a young cell triggers the write barrier.
    heap.collect_with_roots_visitor(&rv);
    let old_cell = boa_heap::cell_ptr_from_raw_value(root.get()).expect("child survived full");
    let old_ctx = ContextCellHandle::from_cell_ptr(old_cell);
    let young_cell = heap.alloc_managed_raw(456u64);
    assert!(heap.is_old(old_cell) && heap.is_young(young_cell));
    old_ctx.set_raw(4, TracedValue::from_cell_ptr(young_cell));
    assert!(heap.is_logged(old_cell));
    heap.collect_minor_with_roots_visitor(&rv);
    let post_wb = ContextCellHandle::from_cell_ptr(
        boa_heap::cell_ptr_from_raw_value(root.get()).expect("live"),
    );
    let relocated_young =
        boa_heap::cell_ptr_from_raw_value(post_wb.get_raw(4)).expect("young cell survived WB");
    assert_ne!(relocated_young, young_cell);
    assert!(heap.verify_with_visitor(&rv).is_ok());

    // Dropping the root exercises `finalize_context_cell` to release all RC leaves cleanly.
    let empty_rv = Visitor::new();
    heap.collect_with_roots_visitor(&empty_rv);
    assert!(heap.verify_with_visitor(&empty_rv).is_ok());
}

#[test]
fn closure_context_chain_tdz_and_direct_eval_dynamic_grow_under_zeal() {
    let context = &mut Context::default();
    context.heap_mut().set_verify_on_gc(true);
    context.heap_mut().set_move_all(true);
    context.heap_mut().set_zeal(Some(32));

    // TDZ check on uninitialized `let` backed by `ContextCell` `HOLE` sentinel.
    let tdz = context.eval(Source::from_bytes("(() => { return x; let x = 1; })()"));
    let err = tdz.expect_err("TDZ read before let initialization must throw");
    assert_eq!(
        err.as_native().map(crate::JsNativeError::kind),
        Some(&JsNativeErrorKind::Reference)
    );

    // Nested closures expose `FunctionObjectCell::context` chained via `ContextHeader::parent`.
    eval(
        context,
        indoc! {r#"
            function outer(a) {
                let b = a + 1;
                {
                    let c = b + 2;
                    return function inner(d) {
                        return a + b + c + d;
                    };
                }
            }
            var closure = outer(10);
        "#},
    );
    let closure = eval(context, "closure").as_object().expect("closure");
    assert!(cell_is_function(closure.cell_ptr()));
    let top_ctx = cell_function_context(closure.cell_ptr()).expect("closure has ContextCell");
    // SAFETY: `closure` is live and `FUNCTION_CONTEXT_OFFSET` holds `Cell<RawValue>`.
    unsafe {
        assert_eq!(
            RawValue::from_bits(read_u64_at(closure.cell_ptr(), FUNCTION_CONTEXT_OFFSET)),
            top_ctx.to_raw_value().expect("ctx raw")
        );
    }
    let ctx_handle = ContextCellHandle::from_cell_ptr(top_ctx);
    assert!(
        ctx_handle.parent().is_some(),
        "inner block ContextCell must link to enclosing function ContextCell"
    );
    assert_eq!(eval(context, "closure(5)"), JsValue::from(10 + 11 + 13 + 5));

    // Non-strict direct `eval` dynamically grows `FunctionEnvironment`'s `ContextCell` on every
    // distinct binding name, supports closures reading the new bindings, and supports `delete`.
    let eval_res = eval(
        context,
        indoc! {r#"
            function runDynamicEval(seed) {
                let captured = seed;
                const sName = 'dynStr_' + seed;
                const oName = 'dynObj_' + seed;
                eval("var " + sName + " = 'val_' + seed; var " + oName + " = { n: seed * 3 };");
                const reader = eval("() => " + sName + " + ':' + " + oName + ".n + ':' + captured");
                const before = reader();
                const delOk = eval("delete " + sName);
                let afterDeleted = 'present';
                try {
                    eval(sName);
                } catch (e) {
                    afterDeleted = e.name;
                }
                return before + '|' + delOk + '|' + afterDeleted;
            }
            let out = '';
            for (let i = 1; i <= 5; i++) {
                out = runDynamicEval(i);
            }
            out;
        "#},
    );
    assert_eq!(
        eval_res,
        JsValue::from(js_string!("val_5:15:5|true|ReferenceError"))
    );

    context.collect_heap();
    context
        .verify_heap()
        .expect("heap valid after closure context chain and direct eval grow stress");
}
