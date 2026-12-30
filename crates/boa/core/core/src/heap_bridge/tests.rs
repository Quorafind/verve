//! Integration unit tests for `boa_engine::heap_bridge` (`Context`, `Vm`, and 8-byte facades).

#![forbid(unsafe_code)]

use core::mem::size_of;
use std::cell::Cell;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use crate::builtins::OrdinaryObject;
use crate::context::intrinsics::Intrinsics;
use crate::context::{ContextBuilder, DefaultHooks, HostHooks};
use crate::heap::{
    FacadeObject, FacadeValue, Heap, HeapValue, ManagedCell, Member, Trace, Value, ValueTag,
    Visitor,
};
use crate::object::{FunctionObjectBuilder, JsObject};
use crate::vm::{GcZeal, HeapOptions};
use crate::{Context, JsValue, NativeFunction, Source, js_string};

struct DropFlag(Arc<AtomicUsize>);

impl Drop for DropFlag {
    fn drop(&mut self) {
        self.0.fetch_add(1, Ordering::Relaxed);
    }
}

#[derive(Trace)]
struct EngineCell {
    label: u64,
    link: Member<ManagedCell<EngineCell>>,
    val: HeapValue,
    #[boa_heap(ignore)]
    _drop: DropFlag,
}

impl EngineCell {
    fn new(label: u64, drops: &Arc<AtomicUsize>) -> Self {
        Self {
            label,
            link: Member::null(),
            val: HeapValue::undefined(),
            _drop: DropFlag(Arc::clone(drops)),
        }
    }
}

#[test]
fn context_scope_nesting_escape_and_interleaved_js_eval() {
    let drops = Arc::new(AtomicUsize::new(0));
    let mut context = Context::default();
    context.heap_options_mut().verify = true;

    let (outer_ptr, inner_temp_ptr) = context.scope(|context, outer| {
        let (escaped, temp_ptr) = context.scope(|context, inner| {
            let a = context.alloc_managed(inner, EngineCell::new(100, &drops));
            let b = context.alloc_managed(inner, EngineCell::new(200, &drops));

            // Evaluate JS while simultaneously holding `Local` handles in an active `Scope`.
            let js_sum = context
                .eval(Source::from_bytes("let x = 20; x + 22"))
                .expect("JS eval succeeds inside Context::scope");
            assert_eq!(js_sum.as_i32(), Some(42));

            {
                let no_gc = context.no_gc();
                let ga = a.get(no_gc);
                ga.as_ref().value().val.set(
                    ga,
                    Value::from_i32(js_sum.as_i32().expect("i32")),
                    context.heap(),
                );
            }

            context.collect_heap();
            assert!(context.heap().is_live(a.cell_ptr()));
            assert!(context.heap().is_live(b.cell_ptr()));
            (inner.escape(outer, a), b.cell_ptr())
        });

        // Inner scope exited: `b` is unrooted while `escaped` stays rooted in `outer`.
        context.collect_heap();
        assert!(context.verify_heap().is_ok());
        assert!(context.heap().is_live(escaped.cell_ptr()));
        assert!(!context.heap().is_live(temp_ptr));
        assert_eq!(drops.load(Ordering::Relaxed), 1);

        let no_gc = context.no_gc();
        let cell = escaped.get(no_gc).as_ref().value();
        assert_eq!(cell.label, 100);
        assert_eq!(cell.val.get(no_gc).as_i32(), Some(42));

        (escaped.cell_ptr(), temp_ptr)
    });

    assert_eq!(context.heap().live_locals(), 0);
    context.collect_heap();
    assert!(context.verify_heap().is_ok());
    assert!(!context.heap().is_live(outer_ptr));
    assert!(!context.heap().is_live(inner_temp_ptr));
    assert_eq!(drops.load(Ordering::Relaxed), 2);
}

#[test]
fn context_heap_options_sync_verify_and_zeal_to_boa_heap() {
    let handle = std::thread::spawn(|| {
        let drops = Arc::new(AtomicUsize::new(0));
        let mut context = Context::default();
        assert_eq!(context.heap().zeal(), None);
        assert!(!context.heap().verify_on_gc());

        {
            let mut opts = context.heap_options_mut();
            opts.verify = true;
            opts.zeal = GcZeal::FullEvery(2);
        }
        assert!(context.heap().verify_on_gc());
        assert_eq!(context.heap().zeal(), Some(2));

        context.scope(|context, scope| {
            let before = context.heap_stats().collections;
            let kept = context.alloc_managed(scope, EngineCell::new(1, &drops));
            assert_eq!(context.heap_stats().collections, before);

            // Second allocation hits FullEvery(2) inside `Context::alloc_managed` and runs a
            // full verified collection immediately under the active `Scope`.
            let second = context.alloc_managed(scope, EngineCell::new(2, &drops));
            assert_eq!(context.heap_stats().collections, before + 1);
            assert!(context.heap().is_live(kept.cell_ptr()));
            assert!(context.heap().is_live(second.cell_ptr()));
        });

        context.set_heap_options(HeapOptions {
            zeal: GcZeal::Off,
            move_all: false,
            verify: true,
        });
        assert_eq!(context.heap().zeal(), None);
        assert!(context.heap().verify_on_gc());

        context.collect_heap();
        assert_eq!(drops.load(Ordering::Relaxed), 2);
        assert!(context.verify_heap().is_ok());
    });
    handle.join().expect("options sync thread succeeded");
}

#[test]
fn vm_heap_roots_keep_cells_alive_across_zeal_and_reclaim_on_pop() {
    let handle = std::thread::spawn(|| {
        let drops = Arc::new(AtomicUsize::new(0));
        let mut context = Context::default();
        context.set_heap_options(HeapOptions {
            zeal: GcZeal::Alloc,
            move_all: false,
            verify: true,
        });

        let (vm_rooted_ptr, child_ptr) = context.scope(|context, scope| {
            let parent = context.alloc_managed(scope, EngineCell::new(10, &drops));
            let child = context.alloc_managed(scope, EngineCell::new(20, &drops));
            {
                let no_gc = context.no_gc();
                let p = parent.get(no_gc);
                p.as_ref()
                    .value()
                    .link
                    .set(p, child.get(no_gc), context.heap());
            }
            context.push_vm_heap_root(parent.cell_ptr());
            (parent.cell_ptr(), child.cell_ptr())
        });

        assert_eq!(context.vm_heap_roots(), &[vm_rooted_ptr]);
        let mut visitor = Visitor::new();
        context.trace_heap_roots(&mut visitor);
        assert!(visitor.cells().contains(&vm_rooted_ptr));

        // Even under GcZeal::Alloc + verify, allocating new cells must preserve VM-rooted graphs.
        context.scope(|context, scope| {
            let _fresh = context.alloc_managed(scope, EngineCell::new(30, &drops));
            assert!(context.heap().is_live(vm_rooted_ptr));
            assert!(context.heap().is_live(child_ptr));
        });

        context.collect_heap();
        assert!(context.heap().is_live(vm_rooted_ptr));
        assert!(context.heap().is_live(child_ptr));
        assert_eq!(drops.load(Ordering::Relaxed), 1);

        // Pop the VM root and confirm both parent and child are reclaimed cleanly.
        assert_eq!(context.pop_vm_heap_root(), Some(vm_rooted_ptr));
        assert!(context.vm_heap_roots().is_empty());
        context.set_heap_options(HeapOptions {
            zeal: GcZeal::Off,
            move_all: false,
            verify: true,
        });
        context.collect_heap();
        assert!(!context.heap().is_live(vm_rooted_ptr));
        assert!(!context.heap().is_live(child_ptr));
        assert_eq!(drops.load(Ordering::Relaxed), 3);
    });
    handle.join().expect("vm root thread succeeded");
}

#[test]
fn facade_value_and_object_8byte_nan_boxed_roundtrip_and_refcount() {
    assert_eq!(size_of::<FacadeValue>(), 8);
    assert_eq!(size_of::<FacadeObject>(), 8);

    let drops = Arc::new(AtomicUsize::new(0));
    let mut context = Context::default();
    context.heap_options_mut().verify = true;

    // Scalars stay inline with zero extra RawGlobalSlot allocations.
    let base_globals = context.heap().live_raw_globals();
    let fv_int = FacadeValue::from_i32(-12345);
    let fv_f64 = FacadeValue::from_f64(3.5);
    let fv_nan = FacadeValue::from_f64(f64::NAN);
    let fv_bool = FacadeValue::from_bool(true);
    let fv_null = FacadeValue::null();
    let fv_undef = FacadeValue::undefined();
    assert_eq!(context.heap().live_raw_globals(), base_globals);
    assert_eq!(fv_int.as_i32(), Some(-12345));
    assert_eq!(fv_f64.as_f64(), Some(3.5));
    assert!(fv_nan.as_f64().is_some_and(f64::is_nan));
    assert_eq!(fv_bool.as_bool(), Some(true));
    assert!(fv_null.is_null());
    assert!(fv_undef.is_undefined());
    assert_eq!(fv_int.ref_count(), None);
    assert_eq!(fv_int.tag(), ValueTag::Int32);
    assert_eq!(fv_int.to_heap_value(context.no_gc()).as_i32(), Some(-12345));

    // Objects pack an 8-byte aligned RawGlobalSlot under OBJECT_TAG and keep targets alive.
    let facade_val = context.scope(|context, scope| {
        let cell = context.alloc_managed(scope, EngineCell::new(77, &drops));
        let no_gc = context.no_gc();
        FacadeValue::from_gc(context.heap(), cell.get(no_gc))
    });

    assert!(facade_val.is_object());
    assert_eq!(facade_val.ref_count(), Some(1));
    assert_eq!(context.heap().live_raw_globals(), base_globals + 1);

    let facade_clone = facade_val.clone();
    let facade_obj = facade_val.as_object().expect("object facade");
    assert_eq!(facade_val.ref_count(), Some(3));
    assert_eq!(facade_obj.ref_count(), 3);
    assert_eq!(facade_val, facade_clone);

    let widened = facade_obj.to_facade_value();
    assert_eq!(facade_obj.ref_count(), 4);
    assert_eq!(widened, facade_val);

    context.collect_heap();
    assert!(context.verify_heap().is_ok());
    let live_ptr = facade_obj
        .cell_ptr(context.no_gc())
        .expect("live cell pointer after moving GC");
    assert!(context.heap().is_live(live_ptr));
    {
        let no_gc = context.no_gc();
        let gc = facade_val
            .as_gc::<ManagedCell<EngineCell>>(no_gc)
            .expect("ManagedCell downcast");
        assert_eq!(gc.as_ref().value().label, 77);
        assert_eq!(
            facade_obj
                .as_gc::<ManagedCell<EngineCell>>(no_gc)
                .map(|c| c.as_ref().value().label),
            Some(77)
        );
        assert_eq!(facade_obj.cell_ptr(no_gc), Some(live_ptr));
    }

    // Dropping handles decrements refcount without `&mut Context`; zero triggers collection & reuse.
    let slots_before = context.heap().raw_global_slot_count();
    drop(widened);
    drop(facade_clone);
    drop(facade_obj);
    assert_eq!(facade_val.ref_count(), Some(1));
    drop(facade_val);
    assert_eq!(context.heap().live_raw_globals(), base_globals);

    context.collect_heap();
    assert!(context.verify_heap().is_ok());
    assert!(!context.heap().is_live(live_ptr));
    assert_eq!(drops.load(Ordering::Relaxed), 1);

    // A fresh FacadeObject reuses the freed RawGlobalSlot without growing slab capacity.
    let reused = context.scope(|context, scope| {
        let next = context.alloc_managed(scope, EngineCell::new(88, &drops));
        FacadeObject::from_gc(context.heap(), next.get(context.no_gc()))
    });
    assert_eq!(context.heap().live_raw_globals(), base_globals + 1);
    assert_eq!(context.heap().raw_global_slot_count(), slots_before);
    drop(reused);
    context.collect_heap();
    assert_eq!(drops.load(Ordering::Relaxed), 2);
}

struct HeapInitProbeHooks {
    global_object_calls: Rc<Cell<usize>>,
    global_this_calls: Rc<Cell<usize>>,
    saw_verify_on_gc: Rc<Cell<bool>>,
}

impl HostHooks for HeapInitProbeHooks {
    fn create_global_object_in(&self, intrinsics: &Intrinsics, heap: &mut Heap) -> JsObject {
        self.global_object_calls
            .set(self.global_object_calls.get() + 1);
        self.saw_verify_on_gc.set(heap.verify_on_gc());
        // Intrinsics were already allocated in the same heap that moves into `Context`.
        assert!(heap.stats().allocated_bytes > 0);
        JsObject::with_object_proto_in(intrinsics.constructors().object().prototype(), heap)
    }

    fn create_global_this_in(
        &self,
        _intrinsics: &Intrinsics,
        _heap: &mut Heap,
    ) -> Option<JsObject> {
        self.global_this_calls.set(self.global_this_calls.get() + 1);
        None
    }
}

#[test]
fn context_builder_initializes_heap_before_realm_with_verify_option() {
    let global_object_calls = Rc::new(Cell::new(0));
    let global_this_calls = Rc::new(Cell::new(0));
    let saw_verify_on_gc = Rc::new(Cell::new(false));
    let hooks = Rc::new(HeapInitProbeHooks {
        global_object_calls: Rc::clone(&global_object_calls),
        global_this_calls: Rc::clone(&global_this_calls),
        saw_verify_on_gc: Rc::clone(&saw_verify_on_gc),
    });

    let mut context = ContextBuilder::new()
        .host_hooks(hooks)
        .heap_options(HeapOptions {
            zeal: GcZeal::Off,
            move_all: false,
            verify: true,
        })
        .build()
        .expect("ContextBuilder::build should succeed");

    assert_eq!(global_object_calls.get(), 1);
    assert_eq!(global_this_calls.get(), 1);
    assert!(saw_verify_on_gc.get());
    assert!(context.heap().verify_on_gc());
    assert!(context.heap_stats().allocated_bytes > 0);
    context.collect_heap();
    assert_eq!(context.heap_stats().collections, 1);
    assert!(context.verify_heap().is_ok());

    let val = context
        .eval(Source::from_bytes("1 + 2"))
        .expect("eval should succeed in initialized realm");
    assert_eq!(val.as_i32(), Some(3));
}

#[test]
fn context_create_realm_uses_realm_create_in_and_isolates_realms() {
    let global_object_calls = Rc::new(Cell::new(0));
    let global_this_calls = Rc::new(Cell::new(0));
    let saw_verify_on_gc = Rc::new(Cell::new(false));
    let hooks = Rc::new(HeapInitProbeHooks {
        global_object_calls: Rc::clone(&global_object_calls),
        global_this_calls: Rc::clone(&global_this_calls),
        saw_verify_on_gc: Rc::clone(&saw_verify_on_gc),
    });

    let mut context = ContextBuilder::new()
        .host_hooks(hooks)
        .heap_options(HeapOptions {
            zeal: GcZeal::Off,
            move_all: false,
            verify: true,
        })
        .build()
        .expect("initial context build succeeds");

    context
        .eval(Source::from_bytes(
            "globalThis.realmTag = 'first'; globalThis.onlyFirst = 123;",
        ))
        .expect("first realm setup succeeds");
    let first_proto = context.intrinsics().constructors().object().prototype();

    let second = context.create_realm().expect("create_realm succeeds");
    assert_eq!(global_object_calls.get(), 2);
    assert_eq!(global_this_calls.get(), 2);
    assert!(context.verify_heap().is_ok());

    let first = context.enter_realm(second);
    let second_proto = context.intrinsics().constructors().object().prototype();
    assert!(!JsObject::equals(&first_proto, &second_proto));

    let isolated = context
        .eval(Source::from_bytes(
            "globalThis.realmTag = 'second'; typeof globalThis.onlyFirst === 'undefined'",
        ))
        .expect("second realm eval succeeds");
    assert_eq!(isolated.as_boolean(), Some(true));

    let _second = context.enter_realm(first);
    let first_check = context
        .eval(Source::from_bytes(
            "globalThis.realmTag === 'first' && globalThis.onlyFirst === 123",
        ))
        .expect("first realm stays intact");
    assert_eq!(first_check.as_boolean(), Some(true));
}

#[test]
fn context_collect_gc_reclaims_boa_heap_cells_and_cycles() {
    let handle = std::thread::spawn(|| {
        let heap_drops = Arc::new(AtomicUsize::new(0));
        let mut context = ContextBuilder::new()
            .heap_options(HeapOptions {
                zeal: GcZeal::Off,
                move_all: false,
                verify: true,
            })
            .build()
            .expect("context build succeeds");

        let heap_cell_ptr = context.scope(|context, scope| {
            let cell = context.alloc_managed(scope, EngineCell::new(99, &heap_drops));
            cell.cell_ptr()
        });

        let cycle = JsObject::with_null_proto_in(context.heap_mut());
        cycle
            .set(js_string!("self"), cycle.clone(), false, &mut context)
            .expect("self property assignment succeeds");
        let weak_cycle = cycle.downgrade();

        drop(cycle);

        assert_eq!(heap_drops.load(Ordering::Relaxed), 0);
        assert!(weak_cycle.is_alive());

        context.collect_gc();

        assert_eq!(heap_drops.load(Ordering::Relaxed), 1);
        assert!(!context.heap().is_live(heap_cell_ptr));
        assert!(!weak_cycle.is_alive());
        assert!(context.verify_heap().is_ok());
    });
    handle.join().expect("collect_gc test thread succeeded");
}

#[test]
fn explicit_heap_object_constructors_and_default_hooks_work() {
    let mut context = Context::default();
    let obj_proto = context.intrinsics().constructors().object().prototype();

    let null_obj = JsObject::with_null_proto_in(context.heap_mut());
    assert!(null_obj.is_ordinary());
    assert!(null_obj.prototype().is_none());

    let ordinary = JsObject::with_object_proto_in(obj_proto.clone(), context.heap_mut());
    assert!(ordinary.is_ordinary());
    assert_eq!(ordinary.prototype(), Some(obj_proto.clone()));

    let with_data =
        JsObject::from_proto_and_data_in(obj_proto.clone(), 42.0_f64, context.heap_mut());
    assert_eq!(with_data.prototype(), Some(obj_proto.clone()));
    assert_eq!(
        with_data.downcast_ref::<f64>().map(|v| v.to_bits()),
        Some(42.0_f64.to_bits())
    );

    let shared_typed = JsObject::from_proto_and_data_with_shared_shape_in(
        &context.root_shape,
        obj_proto.clone(),
        true,
        &mut context.heap,
    );
    assert_eq!(shared_typed.prototype(), Some(obj_proto.clone()));
    assert!(*shared_typed.borrow().data());

    let new_typed = JsObject::new_in(
        &context.root_shape,
        obj_proto.clone(),
        7.5_f64,
        &mut context.heap,
    );
    assert_eq!(new_typed.borrow().data().to_bits(), 7.5_f64.to_bits());
    assert!(new_typed.upcast().is::<f64>());

    let unique_typed = JsObject::new_unique_in(None, OrdinaryObject, context.heap_mut());
    assert!(unique_typed.prototype().is_none());
    assert!(unique_typed.upcast().is_ordinary());

    let immutable_proto = JsObject::with_immutable_proto_in(context.heap_mut());
    assert!(immutable_proto.is_ordinary());
    assert!(immutable_proto.prototype().is_none());

    let default_global =
        DefaultHooks.create_global_object_in(context.vm.realm().intrinsics(), &mut context.heap);
    assert!(default_global.is_ordinary());
    assert_eq!(default_global.prototype(), Some(obj_proto));
    assert!(
        DefaultHooks
            .create_global_this_in(context.vm.realm().intrinsics(), &mut context.heap)
            .is_none()
    );

    let func = FunctionObjectBuilder::new(
        context.vm.realm(),
        NativeFunction::from_fn_ptr(|_, _, _| Ok(JsValue::new(7))),
    )
    .name(js_string!("seven"))
    .length(0)
    .build_in(&mut context.heap);
    let result = func
        .call(&JsValue::undefined(), &[], &mut context)
        .expect("FunctionObjectBuilder::build_in call succeeds");
    assert_eq!(result.as_i32(), Some(7));
}

#[test]
fn heap_bridge_slots_implement_boa_heap_trace() {
    use crate::heap::{HeapBox, HeapObj, HeapRefCell, HeapVal, HeapWeakBox, HeapWeakObj};

    fn assert_boa_heap_trace<T: Trace>() {}

    assert_boa_heap_trace::<HeapVal>();
    assert_boa_heap_trace::<HeapObj>();
    assert_boa_heap_trace::<HeapWeakObj>();
    assert_boa_heap_trace::<HeapBox<u64>>();
    assert_boa_heap_trace::<HeapWeakBox<u64>>();
    assert_boa_heap_trace::<HeapRefCell<HeapVal>>();
    assert_boa_heap_trace::<super::RootedBox<u64>>();
}

#[test]
fn rooted_box_target_stays_immobile_across_move_all_collection() {
    let mut context = ContextBuilder::new()
        .heap_options(HeapOptions {
            zeal: GcZeal::Off,
            move_all: true,
            verify: true,
        })
        .build()
        .expect("context build");

    let rooted = super::RootedBox::new_in(123u64, context.heap_mut());
    let before = core::ptr::from_ref(&*rooted);
    context.collect_gc();
    let after = core::ptr::from_ref(&*rooted);

    assert_eq!(
        before, after,
        "RootedBox target must remain at a stable address across move_all GC"
    );
    assert_eq!(*rooted, 123);
}

#[test]
fn sparse_properties_and_job_callback_survive_move_all() {
    use crate::job::{JobCallback, StoredJobCallback};
    use crate::property::{PropertyDescriptorBuilder, PropertyKey};

    let mut context = ContextBuilder::new()
        .heap_options(HeapOptions {
            zeal: GcZeal::Off,
            move_all: true,
            verify: true,
        })
        .build()
        .expect("context build");

    let target = JsObject::with_null_proto_in(context.heap_mut());
    let payload = JsObject::with_null_proto_in(context.heap_mut());
    payload
        .set(js_string!("tag"), 42, false, &mut context)
        .expect("set payload");
    let getter = FunctionObjectBuilder::new(
        context.vm.realm(),
        NativeFunction::from_fn_ptr(|_, _, _| Ok(JsValue::new(99))),
    )
    .build_in(&mut context.heap);

    target.borrow_mut().properties_mut().insert_in(
        &PropertyKey::from(0u32),
        PropertyDescriptorBuilder::new()
            .value(payload)
            .writable(false)
            .enumerable(true)
            .configurable(true)
            .build(),
        context.heap_mut(),
    );
    target.borrow_mut().properties_mut().insert_in(
        &PropertyKey::from(7u32),
        PropertyDescriptorBuilder::new()
            .get(getter.clone())
            .enumerable(false)
            .configurable(true)
            .build(),
        context.heap_mut(),
    );

    let cb_box = super::RootedBox::new_in(
        StoredJobCallback::from_job_callback(JobCallback::new(getter, OrdinaryObject)),
        context.heap_mut(),
    );
    context.collect_gc();
    assert!(context.verify_heap().is_ok());

    let p0 = target
        .borrow()
        .properties()
        .get(&PropertyKey::from(0u32))
        .expect("index 0");
    assert_eq!(p0.writable(), Some(false));
    let p0_obj = p0
        .value()
        .and_then(JsValue::as_object)
        .expect("payload object");
    assert_eq!(
        p0_obj
            .get(js_string!("tag"), &mut context)
            .expect("tag")
            .as_i32(),
        Some(42)
    );

    let p7 = target
        .borrow()
        .properties()
        .get(&PropertyKey::from(7u32))
        .expect("index 7");
    let getter_val = p7.get().and_then(JsValue::as_callable).expect("getter");
    assert_eq!(
        getter_val
            .call(&JsValue::undefined(), &[], &mut context)
            .expect("call")
            .as_i32(),
        Some(99)
    );
    assert_eq!(
        cb_box
            .callback()
            .call(&JsValue::undefined(), &[], &mut context)
            .expect("cb")
            .as_i32(),
        Some(99)
    );
    assert!(context.verify_heap().is_ok());
}

#[test]
fn release_idle_caches_without_code_edges_needs_one_gc_across_realms() {
    let mut context = Context::default();
    context.heap_options_mut().verify = true;
    context.heap_options_mut().move_all = true;
    let second = context.create_realm().expect("second realm");
    let draft = JsObject::with_null_proto_in(context.heap_mut());
    let kept = draft.downgrade();
    context
        .global_object()
        .set(js_string!("draft"), draft, true, &mut context)
        .expect("retain in original realm");
    let first = context.enter_realm(second);
    let dead = JsObject::with_null_proto_in(context.heap_mut()).downgrade();
    let before = context.heap().stats().full_collections;
    context.release_idle_caches();
    assert_eq!(context.heap().stats().full_collections - before, 1);
    assert!(!dead.is_alive());
    assert!(kept.is_alive());
    let _second = context.enter_realm(first);
    let original = context
        .global_object()
        .get(js_string!("draft"), &mut context)
        .expect("read draft");
    assert!(JsObject::equals(
        &kept.upgrade().expect("surviving draft"),
        &original.as_object().expect("same object")
    ));
    assert!(context.verify_heap().is_ok());
}

#[test]
fn independently_rooted_feedback_loses_only_cache_edges_on_idle_mark() {
    use crate::object::shape::v2::TempRoot;
    use crate::vm::feedback::{FeedbackMetadata, FeedbackVector};
    use boa_jit_abi::{FeedbackIcState, FeedbackSlotKind};

    let mut ctx = Context::default();
    ctx.heap_options_mut().verify = true;
    ctx.heap_options_mut().move_all = true;
    let metadata =
        FeedbackMetadata::from_slots(Box::new([FeedbackSlotKind::Ic, FeedbackSlotKind::Closure]));
    // 模拟挂起帧直接保活向量。用可弱引用的对象作为仅经 IC 强边保活的哨兵。
    let vector = TempRoot::new(FeedbackVector::alloc_in(None, &metadata, 0, ctx.heap_mut()));
    let closure = TempRoot::new(FeedbackVector::get_or_create_closure_cell(
        vector.cell_ptr(),
        1,
        ctx.heap_mut(),
    ));
    let sentry = JsObject::with_null_proto_in(ctx.heap_mut());
    let weak = sentry.downgrade();
    FeedbackVector::set_ic_head(
        vector.cell_ptr(),
        0,
        FeedbackIcState::Monomorphic,
        Some(sentry.cell_ptr()),
    );
    drop(sentry);
    ctx.collect_heap();
    assert!(weak.is_alive());
    assert!(FeedbackVector::ic_stub_head(vector.cell_ptr(), 0).is_some());
    let before = ctx.heap().stats().full_collections;
    ctx.release_idle_caches();
    assert_eq!(ctx.heap().stats().full_collections - before, 1);
    assert!(!weak.is_alive());
    assert!(FeedbackVector::ic_stub_head(vector.cell_ptr(), 0).is_none());
    assert_eq!(
        FeedbackVector::ic_state(vector.cell_ptr(), 0),
        FeedbackIcState::Uninitialized
    );
    assert_eq!(
        FeedbackVector::get_or_create_closure_cell(vector.cell_ptr(), 1, ctx.heap_mut()),
        closure.cell_ptr()
    );
    assert!(ctx.verify_heap().is_ok());
}

#[test]
fn deferred_feedback_vector_and_release_idle_caches_preserve_js_and_generators() {
    let mut ctx = Context::default();
    ctx.heap_options_mut().verify = true;
    ctx.heap_options_mut().move_all = true;
    ctx.eval(Source::from_bytes(
        r#"
        function coldOnce(x) { return x + 1; }
        function warmCalls(x) { return x * 2 + 1; }
        function hotLoopOnce(n) {
            let s = 0;
            for (let i = 0; i < n; i++) s += i;
            return s;
        }
        function* suspendedGen(base) {
            let acc = base;
            for (let i = 0; i < 40; i++) {
                acc += i;
                if (i === 35) yield acc;
            }
            return acc;
        }
        globalThis.__cold = coldOnce;
        globalThis.__warm = warmCalls;
        globalThis.__loop = hotLoopOnce;
        globalThis.__gen = suspendedGen(10);
        globalThis.__coldRes = coldOnce(41);
        for (let i = 0; i < 7; i++) warmCalls(i);
        globalThis.__genStep1 = globalThis.__gen.next().value;
        "#,
    ))
    .expect("setup");

    let fb_of = |ctx: &mut Context, name: &str| {
        let f = ctx
            .global_object()
            .get(js_string!(name), ctx)
            .expect("get fn");
        let obj = f.as_object().expect("fn obj");
        crate::object::cell::cell_function_feedback_cell(obj.cell_ptr())
            .and_then(|fc| crate::vm::feedback::FeedbackCell::from_cell(fc).vector())
    };

    assert!(
        fb_of(&mut ctx, "__cold").is_none(),
        "single-call cold function must defer FeedbackVector allocation"
    );
    assert!(
        fb_of(&mut ctx, "__warm").is_none(),
        "7 calls must remain below deferred FeedbackVector threshold"
    );

    // 8th call materializes FeedbackVector and preserves prior invocation count.
    ctx.eval(Source::from_bytes("warmCalls(7)"))
        .expect("8th call");
    let warm_fb = fb_of(&mut ctx, "__warm").expect("8th call materializes FeedbackVector");
    assert_eq!(
        crate::vm::feedback::FeedbackVector::invocation_count(warm_fb),
        8
    );

    // Single call with a hot loop materializes FeedbackVector via JumpLoop.
    let loop_res = ctx
        .eval(Source::from_bytes("hotLoopOnce(100)"))
        .expect("loop");
    assert_eq!(loop_res.as_i32(), Some(4950));
    assert!(
        fb_of(&mut ctx, "__loop").is_some(),
        "hot loop in single-call function must materialize FeedbackVector for OSR"
    );

    // 普通迁移和校验只追踪引用。只有空闲标记才解除反馈向量的保活边。
    ctx.collect_heap();
    assert!(fb_of(&mut ctx, "__warm").is_some());
    assert!(fb_of(&mut ctx, "__loop").is_some());
    let before = ctx.heap().stats().full_collections;
    ctx.release_idle_caches();
    assert_eq!(ctx.heap().stats().full_collections - before, 1);
    assert!(ctx.verify_heap().is_ok());
    assert!(
        fb_of(&mut ctx, "__warm").is_none(),
        "release_idle_caches must detach FeedbackVector"
    );
    assert!(
        fb_of(&mut ctx, "__loop").is_none(),
        "release_idle_caches must detach loop FeedbackVector"
    );

    let cold_val = ctx.eval(Source::from_bytes("__coldRes")).expect("coldRes");
    assert_eq!(cold_val.as_i32(), Some(42));
    let warm_val = ctx
        .eval(Source::from_bytes("warmCalls(10)"))
        .expect("warmCalls");
    assert_eq!(warm_val.as_i32(), Some(21));
    let gen_step1 = ctx
        .eval(Source::from_bytes("__genStep1"))
        .expect("genStep1");
    assert_eq!(gen_step1.as_i32(), Some(640));
    let gen_step2 = ctx
        .eval(Source::from_bytes("__gen.next().value"))
        .expect("gen.next");
    assert_eq!(gen_step2.as_i32(), Some(790));
    let combined = ctx
        .eval(Source::from_bytes(
            "`${__coldRes},${warmCalls(10)},${__genStep1},790`",
        ))
        .expect("template after idle");
    assert_eq!(
        combined
            .to_string(&mut ctx)
            .expect("str")
            .to_std_string_escaped(),
        "42,21,640,790"
    );
    assert!(ctx.verify_heap().is_ok());
}

#[test]
fn managed_code_counts_match_live_cells_across_gc() {
    let mut context = Context::default();
    context.heap_options_mut().move_all = true;
    context.heap_options_mut().verify = true;
    context
        .eval(Source::from_bytes(
            "function f(x){return x+1} globalThis.keep = [f, y => f(y)]; f(5)",
        ))
        .unwrap();
    for _ in 0..3 {
        context.collect_gc();
        let mut actual = 0;
        context.heap.for_each_live_cell(|cell, kind| {
            if cell.is_managed::<crate::vm::CodeBlock>() {
                actual += 1;
                assert!(super::is_managed_cell::<crate::vm::CodeBlock>(cell, kind));
                assert!(!super::is_managed_cell::<EngineCell>(cell, kind));
            }
        });
        let (compiled, lazy, bytes) = context.code_block_memory_summary();
        assert!(compiled > 0 && bytes > 0);
        assert_eq!(actual, compiled + lazy);
        let bins = context.detailed_cell_histogram();
        assert_eq!(
            bins.iter().find(|item| item.0 == "CodeBlock").unwrap().1,
            actual
        );
        assert!(context.verify_heap().is_ok());
    }
    assert_eq!(
        context
            .eval(Source::from_bytes("keep[1](9)"))
            .unwrap()
            .as_number(),
        Some(10.0)
    );
}

#[test]
fn managed_cells_of_equal_size_keep_distinct_types_after_move() {
    #[repr(C)]
    #[derive(Trace)]
    struct First {
        field: u64,
    }

    #[repr(C)]
    #[derive(Trace)]
    struct Second {
        field: u64,
    }

    assert_eq!(
        size_of::<ManagedCell<First>>(),
        size_of::<ManagedCell<Second>>()
    );
    let mut context = Context::default();
    context.heap_options_mut().move_all = true;
    context.heap_options_mut().verify = true;
    context.scope(|context, scope| {
        let first = context.alloc_managed(scope, First { field: 1 });
        let second = context.alloc_managed(scope, Second { field: 2 });
        context.collect_heap();
        let mut found = [0; 2];
        context.heap.for_each_live_cell(|cell, kind| {
            if cell == first.cell_ptr() || cell == second.cell_ptr() {
                let a = cell == first.cell_ptr();
                assert_eq!(super::is_managed_cell::<First>(cell, kind), a);
                assert_eq!(super::is_managed_cell::<Second>(cell, kind), !a);
                found[usize::from(a)] += 1;
            }
        });
        assert_eq!(found, [1, 1]);
    });
}

#[test]
fn release_idle_caches_preserves_cached_closure_and_source() {
    let src = r#"
        function make(seed) {
            let n = seed;
            return function step(delta) { n += delta; return n; };
        }
        globalThis.step = make(11);
        step(5)
    "#;
    let bytes = {
        let mut producer = Context::default();
        let program = crate::Script::parse(Source::from_bytes(src), None, &mut producer).unwrap();
        program.code_cache(&mut producer).unwrap().unwrap()
    };
    let mut context = Context::default();
    context.heap_options_mut().verify = true;
    context.heap_options_mut().move_all = true;
    let prog = crate::Script::from_code_cache(&bytes, src, None, None, &mut context).unwrap();
    assert_eq!(prog.evaluate(&mut context).unwrap().as_number(), Some(16.0));
    drop(prog);
    let function = context
        .global_object()
        .get(js_string!("step"), &mut context)
        .unwrap()
        .as_object()
        .unwrap();
    let lazy = || {
        function
            .downcast_ref::<crate::builtins::function::OrdinaryFunction>()
            .unwrap()
            .codeblock()
            .is_lazy()
    };
    for value in [19.0, 22.0] {
        assert!(!lazy());
        let before = context.heap().stats().full_collections;
        context.release_idle_caches();
        assert_eq!(context.heap().stats().full_collections - before, 2);
        assert!(lazy());
        let body = context
            .eval(Source::from_bytes("step.toString()"))
            .unwrap()
            .to_string(&mut context)
            .unwrap()
            .to_std_string_escaped();
        assert_eq!(body, "function step(delta) { n += delta; return n; }");
        assert_eq!(
            context
                .eval(Source::from_bytes("step(3)"))
                .unwrap()
                .as_number(),
            Some(value)
        );
        assert!(context.verify_heap().is_ok());
    }
}
