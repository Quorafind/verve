//! Unit tests for J1-6: [`TracedValue`], transitional slot wrappers, and weak `ForwardTransition`.

#![forbid(unsafe_code)]

use core::hash::{Hash, Hasher};
use core::mem::{align_of, size_of};
use std::cell::RefCell;
use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use rustc_hash::FxHasher;
use thin_vec::ThinVec;

use crate::builtins::object::OrdinaryObject;
use crate::context::ContextBuilder;
use crate::heap::{
    GcKind, HeapBox, HeapObj, HeapRefCell, HeapVal, HeapWeakBox, HeapWeakObj, ManagedCell, Trace,
    TracedValue, ValueTag, Visitor,
};
use crate::module::Module;
use crate::object::shape::{Shape, SharedShape};
use crate::object::{IndexedProperties, JsObject, WeakJsObject, fallback_heap_allocated_bytes};
use crate::script::Script;
use crate::vm::{GcZeal, HeapOptions};
use crate::{Context, JsBigInt, JsString, JsSymbol, JsValue, Source, js_string};

fn collect_with(heap: &mut boa_heap::Heap, trace_roots: impl FnOnce(&mut Visitor)) {
    let mut visitor = Visitor::new();
    trace_roots(&mut visitor);
    heap.collect_with_roots_visitor(&visitor);
}

struct DropCounter(Arc<AtomicUsize>);

impl Drop for DropCounter {
    fn drop(&mut self) {
        self.0.fetch_add(1, Ordering::Relaxed);
    }
}

#[derive(Trace)]
struct TracedNode {
    id: u64,
    slot: TracedValue,
    #[boa_heap(ignore)]
    _drop: DropCounter,
}

impl TracedNode {
    fn new(id: u64, slot: TracedValue, drops: &Arc<AtomicUsize>) -> Self {
        Self {
            id,
            slot,
            _drop: DropCounter(Arc::clone(drops)),
        }
    }
}

#[test]
fn traced_value_8byte_scalars_and_cyclic_graph_collection() {
    assert_eq!(size_of::<TracedValue>(), 8);
    assert_eq!(align_of::<TracedValue>(), 8);

    let int_v = TracedValue::from_i32(-42);
    let f64_v = TracedValue::from_f64(6.25);
    let nan_v = TracedValue::from_f64(f64::NAN);
    let bool_v = TracedValue::from_bool(true);
    let null_v = TracedValue::null();
    let undef_v = TracedValue::undefined();
    let hole_v = TracedValue::hole();

    assert_eq!(int_v.tag(), ValueTag::Int32);
    assert_eq!(int_v.as_i32(), Some(-42));
    assert_eq!(f64_v.as_f64(), Some(6.25));
    assert!(nan_v.as_f64().is_some_and(f64::is_nan));
    assert_eq!(bool_v.as_bool(), Some(true));
    assert!(null_v.is_null());
    assert!(undef_v.is_undefined());
    assert!(hole_v.is_hole());
    assert!(!int_v.is_external_leaf());

    let drops = Arc::new(AtomicUsize::new(0));
    let mut context = Context::default();
    context.heap_options_mut().verify = true;
    context.collect_heap();
    let baseline_live = context.heap_stats().live_bytes;
    let globals_before = context.heap().live_raw_globals();

    let (a_ptr, b_ptr, c_ptr) = context.scope(|context, scope| {
        let a = context.alloc_managed(scope, TracedNode::new(1, TracedValue::undefined(), &drops));
        let b = context.alloc_managed(scope, TracedNode::new(2, TracedValue::undefined(), &drops));
        let c = context.alloc_managed(scope, TracedNode::new(3, TracedValue::undefined(), &drops));

        {
            let no_gc = context.no_gc();
            let ga = a.get(no_gc);
            let gb = b.get(no_gc);
            let gc = c.get(no_gc);
            ga.as_ref()
                .value()
                .slot
                .set(ga, TracedValue::from_gc(gb), context.heap());
            gb.as_ref()
                .value()
                .slot
                .set(gb, TracedValue::from_gc(ga), context.heap());
            gc.as_ref()
                .value()
                .slot
                .set(gc, TracedValue::from_gc(gc), context.heap());
        }

        // Bare CellPtr under OBJECT_TAG must never allocate RawGlobalSlots.
        assert_eq!(context.heap().live_raw_globals(), globals_before);
        context.collect_heap();
        assert!(context.verify_heap().is_ok());
        assert!(context.heap().is_live(a.cell_ptr()));
        assert!(context.heap().is_live(b.cell_ptr()));
        assert!(context.heap().is_live(c.cell_ptr()));

        let no_gc = context.no_gc();
        let linked = a
            .get(no_gc)
            .as_ref()
            .value()
            .slot
            .as_gc::<ManagedCell<TracedNode>>(no_gc)
            .expect("a -> b edge intact");
        assert_eq!(linked.as_ref().value().id, 2);

        (a.cell_ptr(), b.cell_ptr(), c.cell_ptr())
    });

    context.collect_heap();
    assert!(context.verify_heap().is_ok());
    assert!(!context.heap().is_live(a_ptr));
    assert!(!context.heap().is_live(b_ptr));
    assert!(!context.heap().is_live(c_ptr));
    assert_eq!(drops.load(Ordering::Relaxed), 3);
    assert_eq!(context.heap_stats().live_bytes, baseline_live);
}

#[test]
fn traced_value_external_rc_leaf_roundtrip_and_refcounts() {
    // Verify JsString, JsSymbol, and JsBigInt roundtrip and clone/drop refcounts directly
    // through their native external RC headers (zero TLS side-table).
    let probe = JsString::from("dynamic-heap-traced-leaf-string-unique-rc");
    assert_eq!(probe.refcount(), Some(1));

    let s = TracedValue::from_string(probe.clone());
    assert_eq!(probe.refcount(), Some(2));
    assert!(s.is_external_leaf());

    let sym = TracedValue::from_symbol(JsSymbol::new(Some(js_string!("leaf"))).expect("sym"));
    let big = TracedValue::from_bigint(JsBigInt::from(123_456_789_i64));
    assert_eq!(s.as_string(), Some(probe.clone()));
    assert!(sym.as_symbol().is_some());
    assert_eq!(big.as_bigint(), Some(JsBigInt::from(123_456_789_i64)));

    let s_clone = s.clone();
    assert_eq!(probe.refcount(), Some(3));
    assert_eq!(s, s_clone);
    drop(s_clone);
    assert_eq!(probe.refcount(), Some(2));
    drop(s);
    assert_eq!(probe.refcount(), Some(1));
    drop(sym);
    drop(big);
}

#[test]
fn traced_value_external_rc_leaves_drop_on_overwrite_clear_and_gc_finalize() {
    let cell_drops = Arc::new(AtomicUsize::new(0));
    let mut context = Context::default();
    context.heap_options_mut().verify = true;
    context.collect_heap();
    let baseline_live = context.heap_stats().live_bytes;

    let probe_a = JsString::from("leaf-a-overwrite-rc-probe");
    let probe_b = JsString::from("leaf-b-finalized-rc-probe");
    let probe_c = JsString::from("leaf-c-clear-rc-probe");
    assert_eq!(probe_a.refcount(), Some(1));
    assert_eq!(probe_b.refcount(), Some(1));
    assert_eq!(probe_c.refcount(), Some(1));

    let leaf_a = TracedValue::from_string(probe_a.clone());
    let leaf_b = TracedValue::from_string(probe_b.clone());
    let leaf_c = TracedValue::from_string(probe_c.clone());
    assert_eq!(probe_a.refcount(), Some(2));
    assert_eq!(probe_b.refcount(), Some(2));
    assert_eq!(probe_c.refcount(), Some(2));

    // Repeated clear must release once and never double-free.
    let prev = leaf_c.replace(TracedValue::from_i32(7));
    assert_eq!(probe_c.refcount(), Some(2));
    assert_eq!(prev.as_string(), Some(probe_c.clone()));
    prev.clear();
    prev.clear();
    assert_eq!(probe_c.refcount(), Some(1));
    drop(prev);
    drop(leaf_c);
    assert_eq!(probe_c.refcount(), Some(1));

    let cell_ptr = context.scope(|context, scope| {
        let cell = context.alloc_managed(scope, TracedNode::new(10, leaf_a, &cell_drops));
        {
            let no_gc = context.no_gc();
            let gc = cell.get(no_gc);
            // Overwriting `leaf_a` with `leaf_b` must drop `leaf_a` immediately.
            gc.as_ref().value().slot.set(gc, leaf_b, context.heap());
        }
        assert_eq!(probe_a.refcount(), Some(1));
        assert_eq!(probe_b.refcount(), Some(2));
        cell.cell_ptr()
    });

    // Reclaiming the owning ManagedCell runs finalizer -> TracedValue::drop -> drops `leaf_b`.
    context.collect_heap();
    assert!(context.verify_heap().is_ok());
    assert!(!context.heap().is_live(cell_ptr));
    assert_eq!(cell_drops.load(Ordering::Relaxed), 1);
    assert_eq!(probe_b.refcount(), Some(1));
    assert_eq!(context.heap_stats().live_bytes, baseline_live);
}

#[test]
fn transitional_slot_wrappers_layout_and_semantics() {
    assert_eq!(size_of::<HeapVal>(), size_of::<JsValue>());
    assert_eq!(align_of::<HeapVal>(), align_of::<JsValue>());
    assert_eq!(size_of::<HeapObj>(), size_of::<JsObject>());
    assert_eq!(align_of::<HeapObj>(), align_of::<JsObject>());
    assert_eq!(size_of::<HeapWeakObj>(), size_of::<WeakJsObject>());
    assert_eq!(align_of::<HeapWeakObj>(), align_of::<WeakJsObject>());
    assert_eq!(size_of::<HeapBox<u64>>(), 8);
    assert_eq!(align_of::<HeapBox<u64>>(), 8);
    assert_eq!(size_of::<HeapWeakBox<u64>>(), 8);
    assert_eq!(align_of::<HeapWeakBox<u64>>(), 8);
    assert_eq!(size_of::<HeapRefCell<u64>>(), size_of::<RefCell<u64>>());
    assert_eq!(align_of::<HeapRefCell<u64>>(), align_of::<RefCell<u64>>());
    assert_eq!(size_of::<Shape>(), 16);
    assert_eq!(size_of::<IndexedProperties>(), 16);
    assert_eq!(size_of::<ThinVec<HeapVal>>(), size_of::<ThinVec<JsValue>>());

    let hv = HeapVal::from(JsValue::from(99));
    assert_eq!(hv.as_i32(), Some(99));
    assert_eq!(hv.to_js_value().as_i32(), Some(99));
    assert_eq!(hv.clone().into_js_value().as_i32(), Some(99));
    assert!(HeapVal::undefined().is_undefined());
    assert!(HeapVal::null().is_null());

    let mut heap = boa_heap::Heap::new();
    let obj = JsObject::with_null_proto_in(&mut heap);
    let ho = HeapObj::from(obj.clone());
    let ho_clone = ho.clone();
    assert!(ho.ptr_eq(&ho_clone));
    assert_eq!(ho.addr(), ho_clone.addr());
    #[expect(clippy::mutable_key_type)]
    let mut set = HashSet::new();
    set.insert(ho.clone());
    assert!(set.contains(&ho_clone));
    let weak_obj = ho.downgrade();
    let out_weak = obj.downgrade();
    assert!(weak_obj.is_alive());
    assert!(out_weak.is_alive());
    assert!(weak_obj.upgrade_heap().is_some_and(|u| u.ptr_eq(&ho)));
    drop(set);
    drop(obj);
    collect_with(&mut heap, |v| Trace::trace(&weak_obj, v));
    assert!(!weak_obj.is_alive());
    assert!(weak_obj.upgrade().is_none());
    assert!(!out_weak.is_alive());
    assert!(out_weak.upgrade().is_none());
    drop(out_weak);

    let boxed = HeapBox::new_in(HeapRefCell::new(10u32), &mut heap);
    let weak_box = HeapWeakBox::from_box(&boxed);
    assert!(weak_box.points_to(&boxed));
    assert_eq!(*boxed.borrow(), 10);
    *boxed.borrow_mut() = 25;
    assert_eq!(*boxed.borrow(), 25);
    {
        let _guard = boxed.borrow_mut();
        assert!(boxed.try_borrow().is_err());
        assert!(boxed.try_borrow_mut().is_err());
    }
    assert!(HeapBox::ptr_eq(&boxed, &weak_box.upgrade().expect("live")));
    let _ = boxed;
    collect_with(&mut heap, |v| Trace::trace(&weak_box, v));
    assert!(!weak_box.is_upgradable());
    assert!(weak_box.upgrade().is_none());
    assert_eq!(HeapRefCell::new(7u32).into_inner(), 7);
}

#[test]
fn forward_transition_weak_prototype_keys_collect_and_prune_dead_entries() {
    let mut heap = boa_heap::Heap::new();
    let root = SharedShape::root_in(&mut heap);

    let proto_a = JsObject::with_null_proto_in(&mut heap);
    let weak_a = HeapWeakObj::from_js_object(&proto_a);
    let shape_a = root.change_prototype_transition(Some(proto_a.clone()), &mut heap);
    assert_eq!(root.prototype_transitions_count().0, 1);
    assert_eq!(
        root.lookup_prototype_transition(&Some(proto_a.clone()))
            .map(|s| s.to_addr_usize()),
        Some(shape_a.to_addr_usize())
    );

    // Dropping both `shape_a` and `proto_a` must allow GC to reclaim `proto_a` immediately
    // because `ForwardTransition` holds only a weak prototype key.
    let _ = shape_a;
    drop(proto_a);
    collect_with(&mut heap, |v| {
        Trace::trace(&root, v);
        Trace::trace(&weak_a, v);
    });
    assert!(!weak_a.is_alive());

    // Subsequent lookup automatically prunes the stale weak-key entry.
    assert!(root.lookup_prototype_transition(&None).is_none());
    assert_eq!(root.prototype_transitions_count().0, 0);

    // Mix one dying prototype with one live prototype; inserting a third prunes only the dead one.
    let proto_dead = JsObject::with_null_proto_in(&mut heap);
    let weak_dead = HeapWeakObj::from_js_object(&proto_dead);
    let shape_dead = root.change_prototype_transition(Some(proto_dead.clone()), &mut heap);

    let proto_live = JsObject::with_null_proto_in(&mut heap);
    let shape_live = root.change_prototype_transition(Some(proto_live.clone()), &mut heap);
    assert_eq!(root.prototype_transitions_count().0, 2);

    let _ = shape_dead;
    drop(proto_dead);
    collect_with(&mut heap, |v| {
        Trace::trace(&root, v);
        Trace::trace(&shape_live, v);
        Trace::trace(&weak_dead, v);
    });
    assert!(!weak_dead.is_alive());

    let proto_new = JsObject::with_null_proto_in(&mut heap);
    let shape_new = root.change_prototype_transition(Some(proto_new.clone()), &mut heap);
    assert_eq!(root.prototype_transitions_count().0, 2);
    assert_eq!(
        root.lookup_prototype_transition(&Some(proto_live.clone()))
            .map(|s| s.to_addr_usize()),
        Some(shape_live.to_addr_usize())
    );
    assert_eq!(
        root.lookup_prototype_transition(&Some(proto_new.clone()))
            .map(|s| s.to_addr_usize()),
        Some(shape_new.to_addr_usize())
    );
    drop(proto_new);
    drop(proto_live);
}

#[test]
fn object_storage_indexed_properties_and_private_elements_end_to_end() {
    let mut context = Context::default();
    let res = context
        .eval(Source::from_bytes(
            r#"
            class Boxed {
                #val = 10;
                #double() { return this.#val * 2; }
                get #acc() { return this.#double(); }
                set #acc(v) { this.#val = v; }
                run(next) {
                    this.#acc = next;
                    return this.#acc;
                }
            }
            const arr = [1, 2.5, "three"];
            arr.push({ k: new Boxed().run(21) });
            arr[10] = "sparse";
            arr.shift() + arr[2].k + (arr[9] === "sparse" ? 1 : 0);
            "#,
        ))
        .expect("end-to-end eval succeeds");
    assert_eq!(res.as_i32(), Some(44));
}

fn deterministic_hash<T: Hash>(value: &T) -> u64 {
    let mut hasher = FxHasher::default();
    value.hash(&mut hasher);
    hasher.finish()
}

fn assert_js_map_set_with_colliding_object_keys() {
    let mut context = Context::default();
    let proto = context.intrinsics().constructors().object().prototype();
    let c1 = JsObject::with_object_proto_in(proto.clone(), context.heap_mut());
    let c2 = JsObject::with_object_proto_in(proto.clone(), context.heap_mut());
    let c3 = JsObject::with_object_proto_in(proto, context.heap_mut());
    for obj in [&c1, &c2, &c3] {
        obj.set_identity_hash_for_test(0xABCD_1234);
    }
    let global = context.global_object();
    global
        .set(js_string!("c1"), c1, false, &mut context)
        .expect("set c1");
    global
        .set(js_string!("c2"), c2, false, &mut context)
        .expect("set c2");
    global
        .set(js_string!("c3"), c3, false, &mut context)
        .expect("set c3");

    let res = context
        .eval(Source::from_bytes(
            r#"
            const m = new Map();
            const s = new Set();
            m.set(c1, 10).set(c2, 20).set(c3, 30);
            s.add(c1).add(c2).add(c3);
            const extras = [];
            for (let i = 0; i < 24; i++) {
                const o = { i };
                extras.push(o);
                m.set(o, i * 2);
                s.add(o);
            }
            const beforeOk = m.size === 27 && s.size === 27
                && m.get(c1) === 10 && m.get(c2) === 20 && m.get(c3) === 30
                && extras.every((o, i) => m.get(o) === i * 2 && s.has(o));
            m.delete(c2);
            s.delete(c2);
            beforeOk && m.size === 26 && s.size === 26
                && m.get(c1) === 10 && !m.has(c2) && m.get(c3) === 30
                && s.has(c1) && !s.has(c2) && s.has(c3);
            "#,
        ))
        .expect("Map/Set eval succeeds");
    assert_eq!(res.as_boolean(), Some(true));
}

#[test]
fn js_object_identity_hash_lazy_stable_and_map_set_semantics() {
    // 1. Lazy initialization, borrow_mut safety, and upcast/downcast consistency.
    let mut heap = boa_heap::Heap::new();
    let typed = JsObject::new_unique_in(None, OrdinaryObject, &mut heap);
    assert_eq!(typed.raw_identity_hash(), 0);
    let h = {
        let _mut_guard = typed.borrow_mut();
        typed.identity_hash()
    };
    assert_ne!(h, 0);
    assert_eq!(typed.raw_identity_hash(), h);
    assert_eq!(typed.identity_hash(), h);
    assert_eq!(typed.clone().identity_hash(), h);

    let erased = typed.upcast();
    assert_eq!(erased.identity_hash(), h);
    assert_eq!(HeapObj::from(erased.clone()).identity_hash(), h);
    let roundtrip = erased
        .downcast::<OrdinaryObject>()
        .expect("downcast back to OrdinaryObject");
    assert_eq!(roundtrip.identity_hash(), h);

    // 2. Hash for JsObject / JsValue / HeapObj depends only on identity_hash, not memory address.
    let obj_a = JsObject::with_null_proto_in(&mut heap);
    let obj_b = JsObject::with_null_proto_in(&mut heap);
    assert!(!JsObject::equals(&obj_a, &obj_b));
    obj_a.set_identity_hash_for_test(0x1357_2468);
    obj_b.set_identity_hash_for_test(0x1357_2468);
    assert_eq!(deterministic_hash(&obj_a), deterministic_hash(&obj_b));
    assert_eq!(
        deterministic_hash(&JsValue::from(obj_a.clone())),
        deterministic_hash(&JsValue::from(obj_b.clone()))
    );
    assert_eq!(
        deterministic_hash(&HeapObj::from(obj_a.clone())),
        deterministic_hash(&HeapObj::from(obj_b.clone()))
    );

    let mut set = HashSet::new();
    set.insert(obj_a.clone());
    set.insert(obj_b.clone());
    assert_eq!(set.len(), 2);
    assert!(set.contains(&obj_a) && set.contains(&obj_b));
    drop(set);
    drop(obj_b);
    drop(obj_a);
    drop(roundtrip);

    // 3. End-to-end JS Map and Set with colliding 32-bit identity hashes and distinct objects.
    assert_js_map_set_with_colliding_object_keys();
}

#[test]
fn forward_transition_identity_hash_buckets_collisions_and_pruning() {
    let mut heap = boa_heap::Heap::new();
    let root = SharedShape::root_in(&mut heap);

    // Dedicated null-prototype slot coexists with object-prototype hash buckets.
    let shape_null = root.change_prototype_transition(None, &mut heap);
    assert_eq!(root.prototype_transitions_count().0, 1);
    assert_eq!(
        root.lookup_prototype_transition(&None)
            .map(|s| s.to_addr_usize()),
        Some(shape_null.to_addr_usize())
    );

    // Force three distinct prototype objects into the exact same 32-bit identity hash bucket.
    let proto_a = JsObject::with_null_proto_in(&mut heap);
    let proto_b = JsObject::with_null_proto_in(&mut heap);
    let proto_c = JsObject::with_null_proto_in(&mut heap);
    for proto in [&proto_a, &proto_b, &proto_c] {
        proto.set_identity_hash_for_test(0x5A5A_A5A5);
    }
    let weak_a = HeapWeakObj::from_js_object(&proto_a);
    let weak_b = HeapWeakObj::from_js_object(&proto_b);

    let shape_a = root.change_prototype_transition(Some(proto_a.clone()), &mut heap);
    let shape_b = root.change_prototype_transition(Some(proto_b.clone()), &mut heap);
    assert_ne!(shape_a.to_addr_usize(), shape_b.to_addr_usize());
    assert_eq!(root.prototype_transitions_count().0, 3);

    // Both colliding prototypes hit their respective shapes; absent colliding proto_c misses
    // without disturbing live entries in the same bucket.
    assert_eq!(
        root.lookup_prototype_transition(&Some(proto_a.clone()))
            .map(|s| s.to_addr_usize()),
        Some(shape_a.to_addr_usize())
    );
    assert_eq!(
        root.lookup_prototype_transition(&Some(proto_b.clone()))
            .map(|s| s.to_addr_usize()),
        Some(shape_b.to_addr_usize())
    );
    assert!(root.lookup_prototype_transition(&Some(proto_c)).is_none());
    assert_eq!(root.prototype_transitions_count().0, 3);

    // Collect proto_a while keeping proto_b and null alive; lookup prunes only proto_a.
    let _ = shape_a;
    drop(proto_a);
    collect_with(&mut heap, |v| {
        Trace::trace(&root, v);
        Trace::trace(&shape_b, v);
        Trace::trace(&shape_null, v);
        Trace::trace(&weak_a, v);
        Trace::trace(&weak_b, v);
    });
    assert!(!weak_a.is_alive());
    assert!(weak_b.is_alive());
    assert_eq!(
        root.lookup_prototype_transition(&Some(proto_b.clone()))
            .map(|s| s.to_addr_usize()),
        Some(shape_b.to_addr_usize())
    );
    assert_eq!(root.prototype_transitions_count().0, 2);

    // Collect remaining prototypes and shapes; empty bucket and null slot are pruned cleanly.
    let _ = shape_b;
    drop(proto_b);
    let _ = shape_null;
    collect_with(&mut heap, |v| {
        Trace::trace(&root, v);
        Trace::trace(&weak_b, v);
    });
    assert!(!weak_b.is_alive());
    assert!(root.lookup_prototype_transition(&None).is_none());
    assert_eq!(root.prototype_transitions_count().0, 0);
}

#[test]
fn cutover_zero_fallback_heap_allocations_on_js_eval() {
    let handle = std::thread::spawn(|| {
        let fallback_before = fallback_heap_allocated_bytes();

        let mut context = ContextBuilder::new()
            .heap_options(HeapOptions {
                zeal: GcZeal::Off,
                move_all: false,
                verify: true,
            })
            .build()
            .expect("context build succeeds");

        let result = context
            .eval(Source::from_bytes(
                r#"
                class Counter {
                    #n = 1;
                    inc(d) { this.#n += d; return this.#n; }
                }
                const c = new Counter();
                const m = new Map([[c, [1, 2, 3]]]);
                const s = new Set([c]);
                const wm = new WeakMap([[c, "held"]]);
                const ws = new WeakSet([c]);
                const wr = new WeakRef(c);
                let finalized = 0;
                const fr = new FinalizationRegistry(() => { finalized += 1; });
                fr.register({});
                let resolved = 0;
                Promise.resolve(c.inc(40)).then(v => { resolved = v; });
                m.get(c).length + (s.has(c) ? 1 : 0) + (wm.get(c) === "held" ? 1 : 0)
                    + (ws.has(c) ? 1 : 0) + (wr.deref() === c ? 1 : 0);
                "#,
            ))
            .expect("script eval succeeds");
        assert_eq!(result.as_i32(), Some(7));
        context.collect_gc();
        context.run_jobs().expect("jobs succeed");
        let after = context
            .eval(Source::from_bytes("resolved * 10 + finalized"))
            .expect("post-job eval succeeds");
        assert_eq!(after.as_i32(), Some(411));
        assert!(context.verify_heap().is_ok());

        assert!(context.heap_stats().allocated_bytes > 0);
        assert_eq!(fallback_heap_allocated_bytes(), fallback_before);
    });
    handle.join().expect("cutover allocation thread succeeded");
}

#[test]
fn cutover_self_referential_objects_and_closure_cycles_reclaimed() {
    let mut context = ContextBuilder::new()
        .heap_options(HeapOptions {
            zeal: GcZeal::Off,
            move_all: false,
            verify: true,
        })
        .build()
        .expect("context build succeeds");

    let cycle_obj = context
        .eval(Source::from_bytes(
            r#"
            globalThis.holder = (function make() {
                const a = { tag: "cycle", payload: new Array(64).fill(7) };
                a.self = a;
                const fn = () => a.tag;
                a.fn = fn;
                return a;
            })();
            globalThis.holder;
            "#,
        ))
        .expect("cycle setup succeeds")
        .as_object()
        .expect("cycle is an object");
    let weak = cycle_obj.downgrade();
    assert!(weak.is_alive());
    assert!(weak.upgrade().is_some());

    context
        .eval(Source::from_bytes("globalThis.holder = null;"))
        .expect("clear global holder");
    drop(cycle_obj);
    let live_before = context.heap_stats().live_bytes;

    context.collect_gc();
    assert!(!weak.is_alive());
    assert!(weak.upgrade().is_none());
    assert!(context.heap_stats().live_bytes < live_before);
    assert!(context.verify_heap().is_ok());
}

#[test]
fn cutover_weakmap_external_rc_values_no_leak_on_overwrite_delete_dead_key_and_drop() {
    let mut context = ContextBuilder::new()
        .heap_options(HeapOptions {
            zeal: GcZeal::Off,
            move_all: false,
            verify: true,
        })
        .build()
        .expect("context build succeeds");

    let s_overwrite = JsString::from("weakmap-overwrite-external-rc-probe-1");
    let s_delete = JsString::from("weakmap-delete-external-rc-probe-2");
    let s_dead_key = JsString::from("weakmap-dead-key-external-rc-probe-3");
    let s_drop_map = JsString::from("weakmap-drop-table-external-rc-probe-4");
    for s in [&s_overwrite, &s_delete, &s_dead_key, &s_drop_map] {
        assert_eq!(s.refcount(), Some(1));
    }

    let global = context.global_object();
    for (name, val) in [
        ("sOverwrite", JsValue::from(s_overwrite.clone())),
        ("sDelete", JsValue::from(s_delete.clone())),
        ("sDeadKey", JsValue::from(s_dead_key.clone())),
        ("sDropMap", JsValue::from(s_drop_map.clone())),
    ] {
        global
            .set(js_string!(name), val, false, &mut context)
            .expect("bind global probe");
    }

    // Exercise overwrite, explicit delete, dead-key reclamation, and whole-WeakMap reclamation.
    context
        .eval(Source::from_bytes(
            r#"
            globalThis.wm = new WeakMap();
            globalThis.kLive = {};
            wm.set(kLive, sOverwrite);
            wm.set(kLive, sDelete);
            wm.delete(kLive);
            wm.set({}, sDeadKey);
            wm.set({}, Symbol("dead-sym"));
            wm.set({}, 123456789012345678901234567890n);
            {
                const ephemeral = new WeakMap();
                ephemeral.set(kLive, sDropMap);
            }
            sOverwrite = null;
            sDelete = null;
            sDeadKey = null;
            sDropMap = null;
            "#,
        ))
        .expect("weakmap script succeeds");

    context.collect_gc();
    assert_eq!(s_overwrite.refcount(), Some(1));
    assert_eq!(s_delete.refcount(), Some(1));
    assert_eq!(s_dead_key.refcount(), Some(1));
    assert_eq!(s_drop_map.refcount(), Some(1));
    assert!(context.verify_heap().is_ok());
}

#[test]
fn cutover_out_of_heap_weak_jsobject_clears_on_death_and_relocates_under_move_all() {
    let mut context = ContextBuilder::new()
        .heap_options(HeapOptions {
            zeal: GcZeal::Off,
            move_all: true,
            verify: true,
        })
        .build()
        .expect("context build succeeds");

    let live_obj = JsObject::with_null_proto_in(context.heap_mut());
    live_obj
        .set(js_string!("answer"), JsValue::new(42), false, &mut context)
        .expect("set live answer");
    let dead_obj = JsObject::with_null_proto_in(context.heap_mut());

    let weak_live = live_obj.downgrade();
    let weak_dead = dead_obj.downgrade();
    context
        .global_object()
        .set(js_string!("kept"), live_obj, false, &mut context)
        .expect("root live_obj on global");
    drop(dead_obj);

    context.collect_gc();
    context.collect_gc();
    assert!(context.verify_heap().is_ok());

    assert!(!weak_dead.is_alive());
    assert!(weak_dead.upgrade().is_none());

    let upgraded = weak_live.upgrade().expect("live weak object relocated");
    let answer = upgraded
        .get(js_string!("answer"), &mut context)
        .expect("read relocated property");
    assert_eq!(answer.as_i32(), Some(42));
    let kept = context
        .global_object()
        .get(js_string!("kept"), &mut context)
        .expect("read global kept")
        .as_object()
        .expect("kept is object");
    assert!(JsObject::equals(&upgraded, &kept));
}

#[test]
fn cutover_complex_script_verify_heap_clean_with_move_all_and_iterators() {
    let mut context = ContextBuilder::new()
        .heap_options(HeapOptions {
            zeal: GcZeal::Off,
            move_all: true,
            verify: true,
        })
        .build()
        .expect("context build succeeds");

    let res = context
        .eval(Source::from_bytes(
            r#"
            const map = new Map([[1, "a"], [2, "b"], [3, "c"]]);
            const set = new Set([10, 20, 30]);
            let acc = 0;
            for (const [k] of map) { acc += k; break; }
            for (const v of set) { acc += v; break; }
            const wm = new WeakMap();
            const ws = new WeakSet();
            let live = { v: 7 };
            wm.set(live, "ok");
            ws.add(live);
            const wr = new WeakRef(live);
            let cleaned = 0;
            const fr = new FinalizationRegistry(h => { cleaned += h; });
            fr.register({ dead: true }, 5);
            let promised = 0;
            Promise.resolve(acc).then(x => { promised = x + wr.deref().v; });
            acc;
            "#,
        ))
        .expect("complex script succeeds");
    assert_eq!(res.as_i32(), Some(11));
    assert!(context.verify_heap().is_ok());

    context.collect_gc();
    assert!(context.verify_heap().is_ok());
    context.run_jobs().expect("jobs succeed");
    context.collect_gc();
    assert!(context.verify_heap().is_ok());

    let summary = context
        .eval(Source::from_bytes(
            "promised * 100 + cleaned * 10 + (wm.get(live) === 'ok' && ws.has(live) ? 1 : 0)",
        ))
        .expect("summary eval succeeds");
    assert_eq!(summary.as_i32(), Some(1851));
}

fn setup_generational_old_gen_fixture(context: &mut Context) -> (Script, Module) {
    context
        .eval(Source::from_bytes(
            r#"
            globalThis.oldArr = [];
            globalThis.oldObj = { tag: 0 };
            globalThis.oldMap = new Map();
            globalThis.oldSet = new Set();
            globalThis.oldProto = { base: 1 };
            let closedVal = null;
            globalThis.setClosed = (v) => { closedVal = v; };
            globalThis.getClosed = () => closedVal;
            globalThis.readProp = (o) => o.k;
            let resolveAll, resolveSettled, rejectAny;
            globalThis.pAll = Promise.all([new Promise(r => { resolveAll = r; })]);
            globalThis.pSettled = Promise.allSettled([new Promise(r => { resolveSettled = r; })]);
            globalThis.pAny = Promise.any([new Promise((_, j) => { rejectAny = j; })]);
            globalThis.finishPromises = (v) => { resolveAll(v); resolveSettled(v); rejectAny(v); };
            globalThis.pResult = 0;
            pAll.then(a => { pResult += a[0].round; });
            pSettled.then(a => { pResult += a[0].value.round * 10; });
            pAny.catch(e => { pResult += e.errors[0].round * 100; });
            "#,
        ))
        .expect("old-gen setup succeeds");

    let script = Script::parse(
        Source::from_bytes("globalThis.scriptRan = { ok: 7 }; 7"),
        None,
        context,
    )
    .expect("script parse succeeds");
    let module = Module::parse(
        Source::from_bytes("export const meta = import.meta; export const val = { m: 9 };"),
        None,
        context,
    )
    .expect("module parse succeeds");

    context.collect_gc();
    assert!(context.verify_heap().is_ok());
    (script, module)
}

#[test]
fn generational_write_barriers_survive_minor_moving_gc_with_verify() {
    let mut context = ContextBuilder::new()
        .heap_options(HeapOptions {
            zeal: GcZeal::Off,
            move_all: true,
            verify: true,
        })
        .build()
        .expect("context build succeeds");
    assert!(context.heap().is_generational());

    let (deferred_script, deferred_module) = setup_generational_old_gen_fixture(&mut context);

    for round in 1..=5i32 {
        let code = format!(
            r#"
            (function(r) {{
                const y = {{ round: r, k: r * 3 }};
                oldArr.push(y);
                oldObj.latest = y;
                oldMap.set(r, y);
                oldSet.add(y);
                setClosed(y);
                Object.setPrototypeOf(oldProto, {{ protoRound: r }});
                readProp(y);
                readProp({{ k: r, extra: r }});
                if (r === 3) finishPromises({{ round: r }});
            }})({round});
            "#
        );
        context
            .eval(Source::from_bytes(&code))
            .expect("round mutation succeeds");
        assert_eq!(context.collect_heap_auto(), GcKind::Minor);
        assert!(context.verify_heap().is_ok());
    }

    let script_val = deferred_script
        .evaluate(&mut context)
        .expect("old script eval succeeds");
    assert_eq!(script_val.as_i32(), Some(7));
    let mod_promise = deferred_module.load_link_evaluate(&mut context);
    context.run_jobs().expect("jobs succeed");
    assert_eq!(
        mod_promise.state(),
        crate::builtins::promise::PromiseState::Fulfilled(JsValue::undefined())
    );
    let mod_val = deferred_module
        .namespace(&mut context)
        .get(js_string!("val"), &mut context)
        .expect("module export val")
        .as_object()
        .expect("val is object")
        .get(js_string!("m"), &mut context)
        .expect("val.m");
    assert_eq!(mod_val.as_i32(), Some(9));

    assert_eq!(context.collect_heap_auto(), GcKind::Minor);
    assert!(context.verify_heap().is_ok());
    assert!(context.heap_stats().minor_collections >= 6);

    let check = context
        .eval(Source::from_bytes(
            "oldArr.length === 5 && oldArr[4].round === 5 && oldObj.latest.round === 5 \
             && oldMap.get(4).round === 4 && oldSet.size === 5 && getClosed().round === 5 \
             && Object.getPrototypeOf(oldProto).protoRound === 5 && pResult === 333 \
             && scriptRan.ok === 7",
        ))
        .expect("final verification eval succeeds");
    assert_eq!(check.as_boolean(), Some(true));
}
