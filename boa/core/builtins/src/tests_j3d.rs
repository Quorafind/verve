//! Targeted unit tests for JIT v2 Phase J3-D:
//! - Fixed-layout binary builtins (`ArrayBuffer`, `TypedArray`, `DataView`)
//! - Variable-size `OrdinaryObjectCell` + constructor slack tracking (`7 -> 0`)
//! - Pre-built object literal shapes and copy-on-write constant array templates
//! - `code_cache` format v6 round-trip and moving GC + `Heap::verify` stress.

use boa_jit_abi::{
    ARRAY_BUFFER_FLAG_DETACHED, ARRAY_BUFFER_FLAG_EXTERNAL, ARRAY_BUFFER_FLAG_RESIZABLE,
    ElementsKind,
};
use boa_parser::Source;
use indoc::indoc;

use crate::wrappers::{JsArrayBuffer, JsDataView, JsTypedArray};
use boa_core::{
    Context, JsValue, Script,
    builtins::array_buffer::ArrayBuffer,
    object::{
        cell::{
            cell_array_buffer_ref, cell_header, cell_is_array_buffer, cell_is_data_view,
            cell_is_typed_array, cell_shape_ptr,
        },
        elements::Elements,
        shape::ShapeView,
    },
};

fn eval(context: &mut Context, code: &str) -> JsValue {
    context
        .eval(Source::from_bytes(code))
        .expect("script should succeed")
}

#[test]
fn binary_builtins_fixed_layout_and_sync_under_moving_gc() {
    let context = &mut Context::default();
    context.heap_mut().set_verify_on_gc(true);
    context.heap_mut().set_move_all(true);

    // Resizable ArrayBuffer + TypedArray + DataView.
    let ab_obj = eval(context, "new ArrayBuffer(8, { maxByteLength: 32 })")
        .as_object()
        .expect("ArrayBuffer object");
    let ab_cell = ab_obj.cell_ptr();
    assert!(cell_is_array_buffer(ab_cell));
    let ab_ref = cell_array_buffer_ref(ab_cell);
    assert_eq!(ab_ref.byte_length.get(), 8);
    assert_eq!(ab_ref.max_byte_length.get(), 32);
    assert_eq!(
        ab_ref.ab_flags.get() & ARRAY_BUFFER_FLAG_RESIZABLE,
        ARRAY_BUFFER_FLAG_RESIZABLE
    );
    assert_eq!(ab_ref.ab_flags.get() & ARRAY_BUFFER_FLAG_DETACHED, 0);

    let js_ab = JsArrayBuffer::from_object(ab_obj.clone()).expect("JsArrayBuffer");
    {
        let mut bytes = js_ab.data_mut().expect("mutable slice");
        bytes[0] = 0x11;
        bytes[7] = 0x77;
    }
    assert_eq!(js_ab.data().expect("slice")[7], 0x77);

    // Resize updates flat header fields.
    ab_obj
        .downcast_mut::<ArrayBuffer>()
        .expect("ArrayBuffer downcast")
        .resize(16)
        .expect("resize to 16");
    let ab_ref = cell_array_buffer_ref(ab_obj.cell_ptr());
    assert_eq!(ab_ref.byte_length.get(), 16);
    assert!(!ab_ref.data_ptr.get().is_null());

    // TypedArray and DataView live in 64B cells with `ElementsKind::Typed*`.
    let ta_obj = eval(context, "new Int32Array(new ArrayBuffer(16), 4, 2)")
        .as_object()
        .expect("TypedArray object");
    assert!(cell_is_typed_array(ta_obj.cell_ptr()));
    assert_eq!(
        ShapeView::from_cell(cell_shape_ptr(ta_obj.cell_ptr())).elements_kind(),
        ElementsKind::TypedInt32
    );
    assert_eq!(
        JsTypedArray::from_object(ta_obj.clone())
            .expect("JsTypedArray")
            .length(context)
            .expect("length"),
        2
    );

    let dv_obj = eval(context, "new DataView(new ArrayBuffer(16), 4, 8)")
        .as_object()
        .expect("DataView object");
    assert!(cell_is_data_view(dv_obj.cell_ptr()));
    assert_eq!(
        JsDataView::from_object(dv_obj.clone())
            .expect("JsDataView")
            .byte_length(context)
            .expect("byteLength"),
        8
    );

    // External ArrayBuffer sets EXTERNAL flag and detaches cleanly.
    let mut host_mem = [1u8, 2, 3, 4];
    // SAFETY: `host_mem` outlives the external `ArrayBuffer` within this test scope.
    let ext =
        unsafe { JsArrayBuffer::from_external(host_mem.as_mut_ptr(), host_mem.len(), context) }
            .expect("from_external");
    assert!(ext.is_external());
    let ext_ref = cell_array_buffer_ref(ext.cell_ptr());
    assert_eq!(
        ext_ref.ab_flags.get() & ARRAY_BUFFER_FLAG_EXTERNAL,
        ARRAY_BUFFER_FLAG_EXTERNAL
    );
    assert_eq!(ext_ref.data_ptr.get(), host_mem.as_mut_ptr());

    context.collect_heap();
    context.verify_heap().expect("heap valid after move_all GC");

    // Detach via `downcast_mut::<ArrayBuffer>` (wintertc/runtime path) updates flat fields.
    ab_obj
        .downcast_mut::<ArrayBuffer>()
        .expect("ArrayBuffer downcast")
        .detach(&JsValue::undefined())
        .expect("detach");
    let ab_ref = cell_array_buffer_ref(ab_obj.cell_ptr());
    assert_eq!(ab_ref.byte_length.get(), 0);
    assert!(ab_ref.data_ptr.get().is_null());
    assert_ne!(ab_ref.ab_flags.get() & ARRAY_BUFFER_FLAG_DETACHED, 0);
    assert!(js_ab.data().is_none());

    let detached_ext = ext.detach(&JsValue::undefined()).expect("detach external");
    assert_eq!(detached_ext.as_slice(), &[1, 2, 3, 4]);
    assert!(!ext.is_external());
    context.verify_heap().expect("heap valid after detach");

    // `detach_discard` must detach an external ArrayBuffer without reading its backing pointer
    // (critical after host memory reallocation such as WebAssembly `memory.grow`).
    let mut temp_mem = vec![9u8; 64];
    let raw_ptr = temp_mem.as_mut_ptr();
    let raw_len = temp_mem.len();
    // SAFETY: `ext_discard` is never read after `temp_mem` is dropped; only `detach_discard` runs.
    let ext_discard = unsafe { JsArrayBuffer::from_external(raw_ptr, raw_len, context) }
        .expect("from_external discard");
    drop(temp_mem);
    ext_discard
        .detach_discard(&JsValue::undefined())
        .expect("detach_discard must not dereference freed external memory");
    assert!(!ext_discard.is_external());
    assert!(ext_discard.data().is_none());
    let disc_ref = cell_array_buffer_ref(ext_discard.cell_ptr());
    assert_eq!(disc_ref.byte_length.get(), 0);
    assert!(disc_ref.data_ptr.get().is_null());
    assert_ne!(disc_ref.ab_flags.get() & ARRAY_BUFFER_FLAG_DETACHED, 0);
    context
        .verify_heap()
        .expect("heap valid after detach_discard");
}

#[test]
fn slack_tracking_shrinks_after_seven_constructions_and_handles_overflow_and_dict() {
    let context = &mut Context::default();
    context.heap_mut().set_verify_on_gc(true);
    context.heap_mut().set_move_all(true);

    eval(
        context,
        indoc! {r#"
            function Point(x, y) {
                this.x = x;
                this.y = y;
            }
            var first = new Point(1, 2);
        "#},
    );
    let first = eval(context, "first").as_object().expect("first Point");
    let initial_cap = ShapeView::from_cell(cell_shape_ptr(first.cell_ptr())).inobject_capacity();
    // expected = 2 -> (2 + 8).clamp(4, 64) == 10.
    assert_eq!(initial_cap, 10);

    // Construct 6 more times (total 7) to finish slack tracking (`7 -> 0`).
    eval(
        context,
        "var last; for (let i = 0; i < 6; i++) last = new Point(i, i + 1);",
    );
    let last = eval(context, "last").as_object().expect("last Point");
    let shrunk_shape = ShapeView::from_cell(cell_shape_ptr(last.cell_ptr()));
    assert_eq!(shrunk_shape.inobject_capacity(), 2);
    assert_eq!(shrunk_shape.shape_cell().instance_words.get(), 6);
    // Earlier instances share the shrunk shape cleanly; moving GC trims dead slack tail safely.
    assert_eq!(
        ShapeView::from_cell(cell_shape_ptr(first.cell_ptr())).inobject_capacity(),
        2
    );

    context.collect_heap();
    context
        .verify_heap()
        .expect("heap valid after slack shrink GC");

    // Adding a 3rd property overflows into `SlotArrayCell` without losing existing slots.
    eval(context, "last.z = 'overflow';");
    assert_eq!(
        eval(context, "last.x + ':' + last.y + ':' + last.z"),
        JsValue::from(boa_core::js_string!("5:6:overflow"))
    );
    assert!(cell_header(last.cell_ptr()).slots_ptr().is_some());

    // Converting a shrunk instance to dictionary mode clears inline slots and shrinks cap to 0.
    eval(context, "delete first.x;");
    let dict_shape = ShapeView::from_cell(cell_shape_ptr(first.cell_ptr()));
    assert!(dict_shape.is_unique());
    assert_eq!(dict_shape.inobject_capacity(), 0);
    assert_eq!(dict_shape.shape_cell().instance_words.get(), 4);
    assert_eq!(eval(context, "first.y"), JsValue::from(2));

    // Changing `F.prototype` rebuilds `initial_shape` cleanly for the new prototype.
    eval(
        context,
        "Point.prototype = { tag: 99 }; var next = new Point(7, 8);",
    );
    assert_eq!(
        eval(context, "next.tag + next.x + next.y"),
        JsValue::from(114)
    );

    context.collect_heap();
    context
        .verify_heap()
        .expect("heap valid after overflow, dict, and proto swap");
}

#[test]
fn object_literal_fast_path_fallbacks_and_cross_realm() {
    let context = &mut Context::default();
    context.heap_mut().set_verify_on_gc(true);
    context.heap_mut().set_move_all(true);

    // Fast path: 1..=64 unique non-index named properties share one exact-sized shape.
    eval(
        context,
        indoc! {r#"
            function makePair(a, b) { return { a: a, b: b }; }
            var o1 = makePair(1, 'one');
            var o2 = makePair(2, 'two');
        "#},
    );
    let o1 = eval(context, "o1").as_object().expect("o1");
    let o2 = eval(context, "o2").as_object().expect("o2");
    assert_eq!(cell_shape_ptr(o1.cell_ptr()), cell_shape_ptr(o2.cell_ptr()));
    assert_eq!(
        ShapeView::from_cell(cell_shape_ptr(o1.cell_ptr())).inobject_capacity(),
        2
    );
    assert_eq!(
        eval(
            context,
            "o1.a === 1 && o1.b === 'one' && o2.a === 2 && o2.b === 'two'"
        ),
        JsValue::from(true)
    );

    // Fallbacks: index key, `__proto__`, duplicate key must preserve exact JS semantics.
    assert_eq!(
        eval(
            context,
            "const idx = { '0': 10, a: 20 }; idx[0] === 10 && idx.a === 20"
        ),
        JsValue::from(true)
    );
    assert_eq!(
        eval(
            context,
            "const p = { k: 42 }; const sub = { __proto__: p, a: 1 }; Object.getPrototypeOf(sub) === p && sub.k === 42 && sub.a === 1"
        ),
        JsValue::from(true)
    );
    assert_eq!(
        eval(
            context,
            "const dup = { a: 1, a: 2 }; dup.a === 2 && Object.keys(dup).length === 1"
        ),
        JsValue::from(true)
    );

    // Cross-realm check: calling a realm1 function from realm2 still evaluates in realm1, while
    // evaluating a literal in realm2 uses realm2's Object.prototype, and `LiteralShapeCache`
    // rejects cross-realm prototype mismatches.
    let make_pair = eval(context, "makePair").as_object().expect("makePair");
    let realm1_proto = context.intrinsics().constructors().object().prototype();
    assert_eq!(o1.prototype(), Some(realm1_proto.clone()));

    let realm2 = context.create_realm().expect("realm2");
    let prev = context.enter_realm(realm2);
    let realm2_proto = context.intrinsics().constructors().object().prototype();
    assert_ne!(realm1_proto, realm2_proto);
    let from_r1_fn = make_pair
        .call(
            &JsValue::undefined(),
            &[JsValue::from(3), JsValue::from(4)],
            context,
        )
        .expect("cross-realm call")
        .as_object()
        .expect("r1 fn object");
    assert_eq!(from_r1_fn.prototype(), Some(realm1_proto.clone()));
    let r2_obj = eval(context, "({ a: 3, b: 4 })")
        .as_object()
        .expect("r2 object");
    assert_eq!(r2_obj.prototype(), Some(realm2_proto.clone()));
    let cache = boa_core::vm::code_block::LiteralShapeCache::default();
    cache.set(cell_shape_ptr(o1.cell_ptr()), realm1_proto.cell_ptr());
    assert_eq!(
        cache.get(realm1_proto.cell_ptr()),
        Some(cell_shape_ptr(o1.cell_ptr()))
    );
    assert_eq!(cache.get(realm2_proto.cell_ptr()), None);
    context.enter_realm(prev);

    context.collect_heap();
    context
        .verify_heap()
        .expect("heap valid after object literal tests");
}

#[test]
fn array_literal_cow_template_neg_zero_rc_balance_and_cross_realm() {
    let context = &mut Context::default();
    context.heap_mut().set_verify_on_gc(true);
    context.heap_mut().set_move_all(true);

    // Constant arrays share a COW ElementsCell until written.
    eval(
        context,
        indoc! {r#"
            function makeInts() { return [1, 2, 3]; }
            function makeNegZero() { return [1, -0, 2]; }
            function makeHoleyNegZero() { return [1, , -0]; }
            function makeStrings() { return ['alpha', 'beta', 'gamma']; }
            var a1 = makeInts();
            var a2 = makeInts();
        "#},
    );
    let a1 = eval(context, "a1").as_object().expect("a1");
    let a2 = eval(context, "a2").as_object().expect("a2");
    let e1 = Elements::from_raw_value(cell_header(a1.cell_ptr()).elements_raw()).expect("e1");
    let e2 = Elements::from_raw_value(cell_header(a2.cell_ptr()).elements_raw()).expect("e2");
    assert!(e1.is_cow());
    assert_eq!(e1.cell_ptr(), e2.cell_ptr());

    // Mutating `a1` clones its `ElementsCell`, leaving `a2` and future literals intact.
    eval(context, "a1[0] = 99;");
    let e1_after =
        Elements::from_raw_value(cell_header(a1.cell_ptr()).elements_raw()).expect("e1_after");
    assert!(!e1_after.is_cow());
    assert_ne!(e1_after.cell_ptr(), e2.cell_ptr());
    assert_eq!(
        eval(
            context,
            "a1[0] === 99 && a2[0] === 1 && makeInts()[0] === 1"
        ),
        JsValue::from(true)
    );

    // `-0` stays Float64 (`PackedNumber` / `HoleyNumber`), never downgraded to Int32 `0`.
    let nz = eval(context, "makeNegZero()").as_object().expect("nz");
    assert_eq!(
        ShapeView::from_cell(cell_shape_ptr(nz.cell_ptr())).elements_kind(),
        ElementsKind::PackedNumber
    );
    assert_eq!(
        eval(context, "Object.is(makeNegZero()[1], -0)"),
        JsValue::from(true)
    );

    let hnz = eval(context, "makeHoleyNegZero()")
        .as_object()
        .expect("hnz");
    assert_eq!(
        ShapeView::from_cell(cell_shape_ptr(hnz.cell_ptr())).elements_kind(),
        ElementsKind::HoleyNumber
    );
    assert_eq!(
        eval(
            context,
            "const h = makeHoleyNegZero(); !(1 in h) && Object.is(h[2], -0)"
        ),
        JsValue::from(true)
    );

    // String template RC balance across COW clones + GC sweeps.
    eval(
        context,
        "for (let i = 0; i < 32; i++) { const s = makeStrings(); s[1] = 'mut' + i; }",
    );
    assert_eq!(
        eval(context, "makeStrings().join('-')"),
        JsValue::from(boa_core::js_string!("alpha-beta-gamma"))
    );

    // Cross-realm check for array literal template.
    let make_ints = eval(context, "makeInts").as_object().expect("makeInts");
    let r1_arr_proto = context.intrinsics().constructors().array().prototype();
    let realm2 = context.create_realm().expect("realm2");
    let prev = context.enter_realm(realm2);
    let r2_arr_proto = context.intrinsics().constructors().array().prototype();
    let from_r1_fn = make_ints
        .call(&JsValue::undefined(), &[], context)
        .expect("cross-realm array call")
        .as_object()
        .expect("r1 fn array");
    assert_eq!(from_r1_fn.prototype(), Some(r1_arr_proto));
    let r2_arr = eval(context, "[1, 2, 3]").as_object().expect("r2 array");
    assert_eq!(r2_arr.prototype(), Some(r2_arr_proto));
    context.enter_realm(prev);

    context.collect_heap();
    context
        .verify_heap()
        .expect("heap valid after COW array tests");
}

#[test]
fn code_cache_v6_roundtrip_and_zeal_move_all_stress() {
    let source = indoc! {r#"
        class Box {
            tag = 'box';
            constructor(a, b) {
                this.a = a;
                this.b = b;
            }
        }
        function build(n) {
            const obj = { k: n, label: 'item' };
            const arr = [1, -0, , 'str', true, null, undefined];
            arr[0] = n;
            const b = new Box(n, n + 1);
            return obj.k + arr[0] + b.a + b.b + (Object.is(arr[1], -0) ? 10 : 0) + (!(2 in arr) ? 100 : 0);
        }
        let sum = 0;
        for (let i = 0; i < 10; i++) sum += build(i);
        sum;
    "#};

    let bytes = {
        let context = &mut Context::default();
        let script = Script::parse(Source::from_bytes(source), None, context).expect("parse");
        script
            .code_cache(context)
            .expect("write code cache")
            .expect("script should be cacheable")
    };

    let context = &mut Context::default();
    context.heap_mut().set_verify_on_gc(true);
    context.heap_mut().set_move_all(true);
    context.heap_mut().set_zeal(Some(64));

    let cached =
        Script::from_code_cache(&bytes, source, None, None, context).expect("read code cache v6");
    let result = cached.evaluate(context).expect("evaluate cached script");
    // For i in 0..10: i + i + i + (i+1) + 10 + 100 = 4*i + 111 => sum = 4*45 + 1110 = 1290.
    assert_eq!(result, JsValue::from(1290));
    context.collect_heap();
    context
        .verify_heap()
        .expect("heap valid after code_cache + zeal move_all stress");
}
