//! Unit tests for Phase J3-C: prototype `ValidityCell` cascade invalidation, per-realm
//! `ProtectorCell` / `WATCHED` isolation, and in-heap `NameDictionaryCell` transitions.

use boa_parser::Source;

use crate::{
    Context, JsObject, JsSymbol, JsValue,
    heap::TracedValue,
    js_string,
    object::{
        cell::{cell_header, cell_shape_ptr},
        dictionary::NameDictionary,
        protectors::ProtectorKind,
        prototype::{
            HeapValidityCell, ProtoInfo, ValidityCell, ensure_valid_cell, existing_valid_cell,
        },
        shape::{
            slot::SlotAttributes,
            v2::{ShapeCell, TempRoot},
        },
    },
    property::{Attribute, PropertyKey},
};

const ALL_PROTECTORS: [ProtectorKind; 10] = [
    ProtectorKind::NoElements,
    ProtectorKind::ArraySpecies,
    ProtectorKind::ArrayIterator,
    ProtectorKind::TypedArrayLength,
    ProtectorKind::RegExpExec,
    ProtectorKind::StringIterator,
    ProtectorKind::MapIterator,
    ProtectorKind::SetIterator,
    ProtectorKind::PromiseThen,
    ProtectorKind::PromiseResolve,
];

fn eval_obj(context: &mut Context, code: &str) -> JsObject {
    context
        .eval(Source::from_bytes(code))
        .expect("script succeeds")
        .as_object()
        .expect("result is object")
        .clone()
}

fn eval_str(context: &mut Context, code: &str) -> String {
    context
        .eval(Source::from_bytes(code))
        .expect("script succeeds")
        .to_string(context)
        .expect("string conversion")
        .to_std_string_escaped()
}

#[test]
fn prototype_multilevel_cascade_and_ancestor_reactivation() {
    let context = &mut Context::default();
    let p0 = eval_obj(context, "globalThis.p0 = Object.create(null); p0");
    let p1 = eval_obj(context, "globalThis.p1 = Object.create(p0); p1");
    let p2 = eval_obj(context, "globalThis.p2 = Object.create(p1); p2");
    let p3 = eval_obj(context, "globalThis.p3 = Object.create(p2); p3");
    let _leaf = eval_obj(context, "Object.create(p3)");

    for p in [&p0, &p1, &p2, &p3] {
        assert!(cell_header(p.cell_ptr()).is_prototype());
        assert!(p.borrow().shape().is_prototype_or_watched());
    }

    let vc0 = HeapValidityCell::from_cell_ptr(ensure_valid_cell(p0.cell_ptr(), context.heap_mut()));
    let vc1 = HeapValidityCell::from_cell_ptr(ensure_valid_cell(p1.cell_ptr(), context.heap_mut()));
    let vc2 = HeapValidityCell::from_cell_ptr(ensure_valid_cell(p2.cell_ptr(), context.heap_mut()));
    let vc3 = HeapValidityCell::from_cell_ptr(ensure_valid_cell(p3.cell_ptr(), context.heap_mut()));
    assert!(existing_valid_cell(p3.cell_ptr()).is_some());
    assert!(vc0.is_valid() && vc1.is_valid() && vc2.is_valid() && vc3.is_valid());

    // Mutating the top prototype cascades invalidation across all 4 levels.
    p0.set(js_string!("a"), 1, true, context).expect("set a");
    assert!(!vc0.is_valid() && !vc1.is_valid() && !vc2.is_valid() && !vc3.is_valid());

    // Repeated mutation short-circuits cleanly.
    p0.set(js_string!("b"), 2, true, context).expect("set b");

    // Re-materializing only the leaf validity cell must reactivate ancestors so future top-level
    // mutations still cascade down to the new leaf ValidityCell.
    let vc3_new =
        HeapValidityCell::from_cell_ptr(ensure_valid_cell(p3.cell_ptr(), context.heap_mut()));
    assert!(vc3_new.is_valid());
    p0.set(js_string!("c"), 3, true, context).expect("set c");
    assert!(!vc3_new.is_valid());
}

#[test]
fn prototype_dynamic_reparenting_and_weak_user_cleanup() {
    let context = &mut Context::default();
    let p0 = eval_obj(context, "globalThis.p0 = Object.create(null); p0");
    let p1 = eval_obj(context, "globalThis.p1 = Object.create(p0); p1");
    let p2 = eval_obj(context, "globalThis.p2 = Object.create(null); p2");
    let _leaf = eval_obj(context, "Object.create(p1)");

    let vc_before =
        HeapValidityCell::from_cell_ptr(ensure_valid_cell(p1.cell_ptr(), context.heap_mut()));
    assert!(vc_before.is_valid());

    // Reparent p1 from p0 to p2; old cell must invalidate immediately.
    context
        .eval(Source::from_bytes("Object.setPrototypeOf(p1, p2);"))
        .expect("reparent");
    assert!(!vc_before.is_valid());

    let vc_after =
        HeapValidityCell::from_cell_ptr(ensure_valid_cell(p1.cell_ptr(), context.heap_mut()));
    assert!(vc_after.is_valid());

    // Mutating detached old parent p0 must NOT invalidate p1's new ValidityCell and prunes stale
    // weak user entries on p0.
    p0.set(js_string!("old"), 1, true, context)
        .expect("set old");
    assert!(vc_after.is_valid());
    // SAFETY: `p0`'s shape and `ProtoInfo` are live under no-GC.
    let p0_info = unsafe { ShapeCell::from_cell(cell_shape_ptr(p0.cell_ptr())) }
        .proto_info_ptr()
        .expect("p0 has ProtoInfo");
    assert_eq!(ProtoInfo::from_cell(p0_info).live_user_count(), 0);

    // Mutating the new parent p2 must cascade to p1.
    p2.set(js_string!("new"), 2, true, context)
        .expect("set new");
    assert!(!vc_after.is_valid());
}

fn collect_minor(context: &mut Context) {
    let mut rv = boa_heap::Visitor::new();
    context.trace_heap_roots(&mut rv);
    context.heap_mut().collect_minor_with_roots_visitor(&rv);
}

#[test]
fn prototype_validity_survives_generational_and_moving_gc() {
    let context = &mut Context::default();
    let p0 = eval_obj(context, "globalThis.p0 = Object.create(null); p0");
    let p1 = eval_obj(context, "globalThis.p1 = Object.create(p0); p1");
    let _leaf = eval_obj(context, "Object.create(p1)");

    // Promote p0/p1 and their ProtoInfo cells to the old generation.
    collect_minor(context);
    context.collect_heap();
    assert!(context.verify_heap().is_ok());

    // Allocate a young ValidityCell inside old ProtoInfo (exercises dirty write barrier).
    let vc_cell = ensure_valid_cell(p1.cell_ptr(), context.heap_mut());
    let vc_root = TempRoot::new(vc_cell);
    collect_minor(context);
    assert!(context.verify_heap().is_ok());
    assert!(ValidityCell::is_valid_cell(vc_root.cell_ptr()));

    // Spawn and drop a transient child prototype, then collect to verify dead weak-slot pruning.
    {
        let _tmp = eval_obj(context, "Object.create(Object.create(p0))");
    }
    context.collect_heap();
    assert!(context.verify_heap().is_ok());

    p0.set(js_string!("mutated"), 1, true, context)
        .expect("mutate p0");
    assert!(!ValidityCell::is_valid_cell(vc_root.cell_ptr()));
    assert!(context.verify_heap().is_ok());
}

#[test]
fn protectors_all_intact_after_init_and_watched_mutations() {
    // 1. Fresh context starts with all 10 protectors intact.
    {
        let context = Context::default();
        for kind in ALL_PROTECTORS {
            assert!(
                context.protectors().is_intact(kind),
                "protector {kind:?} tripped during init"
            );
        }
    }

    // 2. Overwriting existing data slot `RegExp.prototype.exec = fn` invalidates only RegExpExec.
    {
        let context = &mut Context::default();
        let res = eval_str(
            context,
            "RegExp.prototype.exec = () => ['hit']; String(/a/.test('x'))",
        );
        assert_eq!(res, "true");
        assert!(!context.protectors().is_intact(ProtectorKind::RegExpExec));
        for kind in ALL_PROTECTORS {
            if kind != ProtectorKind::RegExpExec {
                assert!(context.protectors().is_intact(kind));
            }
        }
    }

    // 3. Direct indexed write on `Array.prototype` & `Array.prototype.push` invalidate NoElements.
    {
        let context = &mut Context::default();
        let res = eval_str(
            context,
            "Array.prototype[0] = 99; String((new Array(1))[0])",
        );
        assert_eq!(res, "99");
        assert!(!context.protectors().is_intact(ProtectorKind::NoElements));
    }
    {
        let context = &mut Context::default();
        assert_eq!(eval_str(context, "Array.prototype.push(7); 'ok'"), "ok");
        assert!(!context.protectors().is_intact(ProtectorKind::NoElements));
    }
}

#[test]
fn protectors_species_typed_array_and_iterator_watched() {
    // 4. Redefining `Array[Symbol.species]` invalidates ArraySpecies.
    {
        let context = &mut Context::default();
        let res = eval_str(
            context,
            "class Sub extends Array {} \
             Object.defineProperty(Array, Symbol.species, { get() { return Sub; } }); \
             String([1, 2].slice(0) instanceof Sub)",
        );
        assert_eq!(res, "true");
        assert!(!context.protectors().is_intact(ProtectorKind::ArraySpecies));
    }

    // 5. Shadowing `length` on a concrete TypedArray prototype invalidates TypedArrayLength.
    {
        let context = &mut Context::default();
        let res = eval_str(
            context,
            "Object.defineProperty(Uint8Array.prototype, 'length', { get() { return 42; } }); \
             String((new Uint8Array(2)).length)",
        );
        assert_eq!(res, "42");
        assert!(
            !context
                .protectors()
                .is_intact(ProtectorKind::TypedArrayLength)
        );
    }

    // 6. Defining `Object.prototype.return` invalidates iterator protectors & entry destructuring.
    {
        let context = &mut Context::default();
        let res = eval_str(
            context,
            "let closed = false; \
             Object.prototype.return = function() { closed = true; return { done: true }; }; \
             for (const [k, v] of ['a'].entries()) { break; } \
             String(closed)",
        );
        assert_eq!(res, "true");
        assert!(!context.protectors().is_intact(ProtectorKind::ArrayIterator));
        assert!(
            !context
                .protectors()
                .is_intact(ProtectorKind::StringIterator)
        );
        assert!(!context.protectors().is_intact(ProtectorKind::MapIterator));
        assert!(!context.protectors().is_intact(ProtectorKind::SetIterator));
    }
}

#[test]
fn cross_realm_protector_isolation() {
    let context = &mut Context::default();
    let realm_b = context.create_realm().expect("create realm B");

    for kind in ALL_PROTECTORS {
        assert!(context.protectors().is_intact(kind));
        assert!(realm_b.intrinsics().protectors().is_intact(kind));
    }

    // Expose Realm B's intrinsics into Realm A and mutate them from Realm A.
    let b_regexp_proto = realm_b.intrinsics().constructors().regexp().prototype();
    let b_array_proto = realm_b.intrinsics().constructors().array().prototype();
    context
        .register_global_property(js_string!("bRegExpProto"), b_regexp_proto, Attribute::all())
        .expect("register bRegExpProto");
    context
        .register_global_property(js_string!("bArrayProto"), b_array_proto, Attribute::all())
        .expect("register bArrayProto");

    context
        .eval(Source::from_bytes(
            "bRegExpProto.exec = () => null; bArrayProto[0] = 1;",
        ))
        .expect("mutate realm B intrinsics from realm A");

    // Realm B's targeted protectors must be tripped while Realm A stays 100% intact.
    assert!(
        !realm_b
            .intrinsics()
            .protectors()
            .is_intact(ProtectorKind::RegExpExec)
    );
    assert!(
        !realm_b
            .intrinsics()
            .protectors()
            .is_intact(ProtectorKind::NoElements)
    );
    for kind in ALL_PROTECTORS {
        assert!(
            context.protectors().is_intact(kind),
            "Realm A protector {kind:?} should remain intact"
        );
    }

    // Conversely, mutating Realm A's `Array[Symbol.species]` must not trip Realm B's.
    context
        .eval(Source::from_bytes(
            "Object.defineProperty(Array, Symbol.species, { value: undefined });",
        ))
        .expect("mutate realm A species");
    assert!(!context.protectors().is_intact(ProtectorKind::ArraySpecies));
    assert!(
        realm_b
            .intrinsics()
            .protectors()
            .is_intact(ProtectorKind::ArraySpecies)
    );
}

fn dict_insert_rooted(
    root: &TempRoot,
    key: PropertyKey,
    attrs: SlotAttributes,
    val: JsValue,
    context: &mut Context,
) -> TempRoot {
    let cur = NameDictionary::from_cell(root.cell_ptr());
    let (next, _, _, _, _) = NameDictionary::insert_or_update_in(
        cur,
        key,
        attrs,
        TracedValue::from_js_value(val),
        context.heap_mut(),
    );
    TempRoot::new(next.cell_ptr())
}

#[test]
fn name_dictionary_crud_rehash_key_order_and_gc_verify() {
    let context = &mut Context::default();
    let init_dict = NameDictionary::alloc_for_count_in(1, context.heap_mut());
    let init_cap = init_dict.bucket_capacity();
    let attrs =
        SlotAttributes::WRITABLE | SlotAttributes::ENUMERABLE | SlotAttributes::CONFIGURABLE;

    let sym1 = JsSymbol::new(Some(js_string!("s1"))).expect("sym1");
    let sym2 = JsSymbol::new(Some(js_string!("s2"))).expect("sym2");

    let mut dict_root = TempRoot::new(init_dict.cell_ptr());
    let obj_val = eval_obj(context, "({ tag: 777 })");
    for (k, v) in [
        (PropertyKey::from(sym1.clone()), JsValue::from(100)),
        (
            PropertyKey::from(js_string!("alpha")),
            obj_val.clone().into(),
        ),
        (PropertyKey::from(sym2.clone()), JsValue::from(200)),
        (
            PropertyKey::from(js_string!("beta")),
            JsValue::from(js_string!("hello")),
        ),
    ] {
        dict_root = dict_insert_rooted(&dict_root, k, attrs, v, context);
    }
    for i in 0..32 {
        let k = PropertyKey::from(js_string!(format!("k{i}")));
        dict_root = dict_insert_rooted(&dict_root, k, attrs, JsValue::from(i), context);
    }

    let dict = NameDictionary::from_cell(dict_root.cell_ptr());
    assert!(dict.bucket_capacity() > init_cap);
    assert!(dict.version() >= 36);

    for i in (0..32).step_by(2) {
        assert!(dict.remove(&PropertyKey::from(js_string!(format!("k{i}")))));
    }
    for i in 32..48 {
        let k = PropertyKey::from(js_string!(format!("k{i}")));
        dict_root = dict_insert_rooted(&dict_root, k, attrs, JsValue::from(i), context);
    }

    collect_minor(context);
    context.collect_heap();
    assert!(context.verify_heap().is_ok());

    let dict = NameDictionary::from_cell(dict_root.cell_ptr());
    let slot_alpha = dict
        .lookup(&PropertyKey::from(js_string!("alpha")))
        .expect("alpha");
    let (_, val_alpha) = dict.get_entry(slot_alpha.index).expect("entry alpha");
    assert!(JsValue::same_value(
        &val_alpha.to_js_value(),
        &obj_val.into()
    ));
    assert!(dict.lookup(&PropertyKey::from(js_string!("k0"))).is_none());
    assert!(dict.lookup(&PropertyKey::from(js_string!("k1"))).is_some());

    let all_keys = dict.keys();
    let first_sym = all_keys
        .iter()
        .position(|k| matches!(k, PropertyKey::Symbol(_)))
        .expect("has symbols");
    assert!(
        all_keys[..first_sym]
            .iter()
            .all(|k| matches!(k, PropertyKey::String(_)))
    );
    assert!(
        all_keys[first_sym..]
            .iter()
            .all(|k| matches!(k, PropertyKey::Symbol(_)))
    );
    assert_eq!(all_keys[0], PropertyKey::from(js_string!("alpha")));
    assert_eq!(all_keys[1], PropertyKey::from(js_string!("beta")));
    assert_eq!(all_keys[first_sym], PropertyKey::from(sym1));
    assert_eq!(all_keys[first_sym + 1], PropertyKey::from(sym2));
}

#[test]
fn four_dictionary_transitions_and_tail_delete_rollback() {
    let context = &mut Context::default();

    // 1a. Tail delete rolls back to parent shared shape instead of switching to dictionary.
    let tail_obj = eval_obj(context, "const t = { a: 1 }; t.b = 2; delete t.b; t");
    let ref_obj = eval_obj(context, "({ a: 1 })");
    assert!(!tail_obj.borrow().shape().is_unique());
    assert_eq!(
        tail_obj.borrow().shape().to_addr_usize(),
        ref_obj.borrow().shape().to_addr_usize()
    );

    // 1b. Non-tail delete switches to dictionary mode.
    let mid_obj = eval_obj(context, "const m = { a: 1, b: 2 }; delete m.a; m");
    assert!(mid_obj.borrow().shape().is_unique());
    assert_eq!(
        mid_obj.get(js_string!("b"), context).expect("get b"),
        JsValue::from(2)
    );

    // 2. Exceeding 1020 properties switches to dictionary mode.
    let big_obj = eval_obj(
        context,
        "const big = {}; for (let i = 0; i < 1025; i++) big['p' + i] = i; big",
    );
    assert!(big_obj.borrow().shape().is_unique());
    assert_eq!(
        big_obj
            .get(js_string!("p1024"), context)
            .expect("get p1024"),
        JsValue::from(1024)
    );

    // 3a. Exceeding 64 outgoing transitions from a non-empty shared shape switches the 65th branch
    // to dictionary mode.
    let res = eval_obj(
        context,
        "const root = Object.create(null); \
         const arr = []; \
         for (let i = 0; i < 65; i++) { const o = Object.create(root); o.base = 0; o['b' + i] = i; arr.push(o); } \
         arr",
    );
    let obj_0 = res
        .get(0, context)
        .expect("0")
        .as_object()
        .expect("obj 0")
        .clone();
    let obj_64 = res
        .get(64, context)
        .expect("64")
        .as_object()
        .expect("obj 64")
        .clone();
    assert!(!obj_0.borrow().shape().is_unique());
    assert!(obj_64.borrow().shape().is_unique());

    // 3b. Empty root shapes (`property_count == 0`) allow up to `MAX_ROOT_SHAPE_BRANCHES` (1024)
    // outgoing transitions before switching the 1025th branch to dictionary mode.
    let root_res = eval_obj(
        context,
        "const emptyRoot = Object.create(null); \
         const rootArr = []; \
         for (let i = 0; i < 1025; i++) { const o = Object.create(emptyRoot); o['r' + i] = i; rootArr.push(o); } \
         rootArr",
    );
    let root_obj_64 = root_res
        .get(64, context)
        .expect("64")
        .as_object()
        .expect("root obj 64")
        .clone();
    let root_obj_1024 = root_res
        .get(1024, context)
        .expect("1024")
        .as_object()
        .expect("root obj 1024")
        .clone();
    assert!(!root_obj_64.borrow().shape().is_unique());
    assert!(root_obj_1024.borrow().shape().is_unique());

    // 4. Data <-> Accessor switches ordinary objects to dictionary, while prototype objects stay fast.
    let non_proto = eval_obj(
        context,
        "const np = { x: 1 }; Object.defineProperty(np, 'x', { get() { return 7; }, configurable: true }); np",
    );
    assert!(non_proto.borrow().shape().is_unique());

    let proto = eval_obj(
        context,
        "const pr = { x: 1 }; Object.create(pr); \
         Object.defineProperty(pr, 'x', { get() { return 9; }, configurable: true }); pr",
    );
    assert!(!proto.borrow().shape().is_unique());
    assert!(cell_header(proto.cell_ptr()).is_prototype());
}
