//! Unit tests for J1-6: [`TracedValue`], transitional slot wrappers, and weak `ForwardTransition`.

#![forbid(unsafe_code)]

use core::hash::{Hash, Hasher};
use core::mem::{align_of, size_of};
use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use boa_gc::{Gc, GcRefCell, WeakGc};
use rustc_hash::FxHasher;
use thin_vec::ThinVec;

use crate::builtins::object::OrdinaryObject;

use crate::heap::{
    HeapBox, HeapObj, HeapRefCell, HeapVal, HeapWeakBox, HeapWeakObj, ManagedCell, Trace,
    TracedValue, ValueTag,
};
use crate::object::shape::{Shape, SharedShape};
use crate::object::{IndexedProperties, JsObject, WeakJsObject};
use crate::vm::GcZeal;
use crate::{Context, JsBigInt, JsString, JsSymbol, JsValue, Source, js_string};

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
        assert_eq!(context.heap().live_raw_globals(), 0);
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
    assert_eq!(context.heap_stats().live_bytes, 0);
}

#[test]
fn traced_value_external_rc_leaf_roundtrip_and_refcounts() {
    let handle = std::thread::spawn(|| {
        assert_eq!(TracedValue::live_external_leaf_count(), 0);

        // Verify JsString, JsSymbol, and JsBigInt roundtrip and clone/drop refcounts.
        let s = TracedValue::from_string(JsString::from("dynamic-heap-traced-leaf-string"));
        let sym = TracedValue::from_symbol(JsSymbol::new(Some(js_string!("leaf"))).expect("sym"));
        let big = TracedValue::from_bigint(JsBigInt::from(123_456_789_i64));
        assert_eq!(TracedValue::live_external_leaf_count(), 3);
        assert_eq!(s.external_ref_count(), Some(1));
        assert_eq!(
            s.as_string(),
            Some(JsString::from("dynamic-heap-traced-leaf-string"))
        );
        assert!(sym.as_symbol().is_some());
        assert_eq!(big.as_bigint(), Some(JsBigInt::from(123_456_789_i64)));

        let s_clone = s.clone();
        assert_eq!(s.external_ref_count(), Some(2));
        assert_eq!(s, s_clone);
        drop(s_clone);
        assert_eq!(s.external_ref_count(), Some(1));
        drop(s);
        drop(sym);
        drop(big);
        assert_eq!(TracedValue::live_external_leaf_count(), 0);
    });
    handle
        .join()
        .expect("external RC roundtrip test thread succeeded");
}

#[test]
fn traced_value_external_rc_leaves_drop_on_overwrite_clear_and_gc_finalize() {
    let handle = std::thread::spawn(|| {
        assert_eq!(TracedValue::live_external_leaf_count(), 0);
        let cell_drops = Arc::new(AtomicUsize::new(0));
        let leaf_drops = Arc::new(AtomicUsize::new(0));
        let mut context = Context::default();
        context.heap_options_mut().verify = true;

        let leaf_a = TracedValue::from_string_with_drop_guard(
            JsString::from("leaf-a-overwrite"),
            Box::new(DropCounter(Arc::clone(&leaf_drops))),
        );
        let leaf_b = TracedValue::from_string_with_drop_guard(
            JsString::from("leaf-b-finalized"),
            Box::new(DropCounter(Arc::clone(&leaf_drops))),
        );
        let leaf_c = TracedValue::from_string_with_drop_guard(
            JsString::from("leaf-c-clear"),
            Box::new(DropCounter(Arc::clone(&leaf_drops))),
        );
        assert_eq!(TracedValue::live_external_leaf_count(), 3);

        // Repeated clear must release once and never double-free.
        let prev = leaf_c.replace(TracedValue::from_i32(7));
        assert_eq!(leaf_drops.load(Ordering::Relaxed), 0);
        assert_eq!(prev.as_string(), Some(JsString::from("leaf-c-clear")));
        prev.clear();
        prev.clear();
        assert_eq!(leaf_drops.load(Ordering::Relaxed), 1);
        drop(prev);
        drop(leaf_c);
        assert_eq!(leaf_drops.load(Ordering::Relaxed), 1);

        let cell_ptr = context.scope(|context, scope| {
            let cell = context.alloc_managed(scope, TracedNode::new(10, leaf_a, &cell_drops));
            {
                let no_gc = context.no_gc();
                let gc = cell.get(no_gc);
                // Overwriting `leaf_a` with `leaf_b` must drop `leaf_a` immediately.
                gc.as_ref().value().slot.set(gc, leaf_b, context.heap());
            }
            assert_eq!(leaf_drops.load(Ordering::Relaxed), 2);
            assert_eq!(TracedValue::live_external_leaf_count(), 1);
            cell.cell_ptr()
        });

        // Reclaiming the owning ManagedCell runs finalizer -> TracedValue::drop -> drops `leaf_b`.
        context.collect_heap();
        assert!(context.verify_heap().is_ok());
        assert!(!context.heap().is_live(cell_ptr));
        assert_eq!(cell_drops.load(Ordering::Relaxed), 1);
        assert_eq!(leaf_drops.load(Ordering::Relaxed), 3);
        assert_eq!(TracedValue::live_external_leaf_count(), 0);
        assert_eq!(context.heap_stats().live_bytes, 0);
    });
    handle
        .join()
        .expect("external RC leaf test thread succeeded");
}

#[test]
fn transitional_slot_wrappers_layout_and_semantics() {
    assert_eq!(size_of::<HeapVal>(), size_of::<JsValue>());
    assert_eq!(align_of::<HeapVal>(), align_of::<JsValue>());
    assert_eq!(size_of::<HeapObj>(), size_of::<JsObject>());
    assert_eq!(align_of::<HeapObj>(), align_of::<JsObject>());
    assert_eq!(size_of::<HeapWeakObj>(), size_of::<WeakJsObject>());
    assert_eq!(align_of::<HeapWeakObj>(), align_of::<WeakJsObject>());
    assert_eq!(size_of::<HeapBox<u64>>(), size_of::<Gc<u64>>());
    assert_eq!(align_of::<HeapBox<u64>>(), align_of::<Gc<u64>>());
    assert_eq!(size_of::<HeapWeakBox<u64>>(), size_of::<WeakGc<u64>>());
    assert_eq!(align_of::<HeapWeakBox<u64>>(), align_of::<WeakGc<u64>>());
    assert_eq!(size_of::<HeapRefCell<u64>>(), size_of::<GcRefCell<u64>>());
    assert_eq!(align_of::<HeapRefCell<u64>>(), align_of::<GcRefCell<u64>>());
    assert_eq!(size_of::<Shape>(), 16);
    assert_eq!(size_of::<IndexedProperties>(), 16);
    assert_eq!(size_of::<ThinVec<HeapVal>>(), size_of::<ThinVec<JsValue>>());

    let handle = std::thread::spawn(|| {
        boa_gc::set_zeal(GcZeal::Off);
        let hv = HeapVal::from(JsValue::from(99));
        assert_eq!(hv.as_i32(), Some(99));
        assert_eq!(hv.to_js_value().as_i32(), Some(99));
        assert_eq!(hv.clone().into_js_value().as_i32(), Some(99));
        assert!(HeapVal::undefined().is_undefined());
        assert!(HeapVal::null().is_null());

        let obj = JsObject::with_null_proto();
        let ho = HeapObj::from(obj.clone());
        let ho_clone = ho.clone();
        assert!(ho.ptr_eq(&ho_clone));
        assert_eq!(ho.addr(), ho_clone.addr());
        let mut set = HashSet::new();
        set.insert(ho.clone());
        assert!(set.contains(&ho_clone));
        let weak_obj = ho.downgrade();
        assert!(weak_obj.is_alive());
        assert!(weak_obj.upgrade_heap().is_some_and(|u| u.ptr_eq(&ho)));
        drop(set);
        drop(ho);
        drop(ho_clone);
        drop(obj);
        boa_gc::force_collect();
        assert!(!weak_obj.is_alive());
        assert!(weak_obj.upgrade().is_none());

        let mut heap = boa_heap::Heap::new();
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
        drop(boxed);
        boa_gc::force_collect();
        assert!(!weak_box.is_upgradable());
        assert!(weak_box.upgrade().is_none());
        assert_eq!(HeapRefCell::new(7u32).into_inner(), 7);
    });
    handle.join().expect("slot wrapper test thread succeeded");
}

#[test]
fn forward_transition_weak_prototype_keys_collect_and_prune_dead_entries() {
    let handle = std::thread::spawn(|| {
        boa_gc::set_zeal(GcZeal::Off);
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
        drop(shape_a);
        drop(proto_a);
        boa_gc::force_collect();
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

        drop(shape_dead);
        drop(proto_dead);
        boa_gc::force_collect();
        assert!(!weak_dead.is_alive());

        let proto_new = JsObject::with_null_proto_in(&mut heap);
        let shape_new = root.change_prototype_transition(Some(proto_new.clone()), &mut heap);
        assert_eq!(root.prototype_transitions_count().0, 2);
        assert_eq!(
            root.lookup_prototype_transition(&Some(proto_live))
                .map(|s| s.to_addr_usize()),
            Some(shape_live.to_addr_usize())
        );
        assert_eq!(
            root.lookup_prototype_transition(&Some(proto_new))
                .map(|s| s.to_addr_usize()),
            Some(shape_new.to_addr_usize())
        );
    });
    handle
        .join()
        .expect("weak forward transition test thread succeeded");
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
    let c1 = JsObject::with_object_proto(context.intrinsics());
    let c2 = JsObject::with_object_proto(context.intrinsics());
    let c3 = JsObject::with_object_proto(context.intrinsics());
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
    let typed = JsObject::new_unique(None, OrdinaryObject);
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
    let obj_a = JsObject::with_null_proto();
    let obj_b = JsObject::with_null_proto();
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

    // 3. End-to-end JS Map and Set with colliding 32-bit identity hashes and distinct objects.
    assert_js_map_set_with_colliding_object_keys();
}

#[test]
fn forward_transition_identity_hash_buckets_collisions_and_pruning() {
    let handle = std::thread::spawn(|| {
        boa_gc::set_zeal(GcZeal::Off);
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
        drop(shape_a);
        drop(proto_a);
        boa_gc::force_collect();
        assert!(!weak_a.is_alive());
        assert!(weak_b.is_alive());
        assert_eq!(
            root.lookup_prototype_transition(&Some(proto_b.clone()))
                .map(|s| s.to_addr_usize()),
            Some(shape_b.to_addr_usize())
        );
        assert_eq!(root.prototype_transitions_count().0, 2);

        // Collect remaining prototypes and shapes; empty bucket and null slot are pruned cleanly.
        drop(shape_b);
        drop(proto_b);
        drop(shape_null);
        boa_gc::force_collect();
        assert!(!weak_b.is_alive());
        assert!(root.lookup_prototype_transition(&None).is_none());
        assert_eq!(root.prototype_transitions_count().0, 0);
    });
    handle
        .join()
        .expect("identity-hash forward transition test thread succeeded");
}
