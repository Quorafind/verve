//! Integration unit tests for `boa_engine::heap_bridge` (`Context`, `Vm`, and 8-byte facades).

#![forbid(unsafe_code)]

use core::mem::size_of;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use crate::heap::{
    FacadeObject, FacadeValue, HeapValue, ManagedCell, Member, Trace, Value, ValueTag, Visitor,
};
use crate::vm::{GcZeal, HeapOptions};
use crate::{Context, Source};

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
    assert_eq!(context.heap_stats().live_bytes, 0);
}

#[test]
fn context_heap_options_sync_verify_and_zeal_to_boa_heap() {
    let handle = std::thread::spawn(|| {
        boa_gc::set_zeal(GcZeal::Off);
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

            // Second allocation hits FullEvery(2) and triggers verified collection.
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
        boa_gc::set_zeal(GcZeal::Off);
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
        assert_eq!(visitor.cells(), &[vm_rooted_ptr]);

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

    // Scalars stay inline with zero RawGlobalSlot allocations.
    let fv_int = FacadeValue::from_i32(-12345);
    let fv_f64 = FacadeValue::from_f64(3.5);
    let fv_nan = FacadeValue::from_f64(f64::NAN);
    let fv_bool = FacadeValue::from_bool(true);
    let fv_null = FacadeValue::null();
    let fv_undef = FacadeValue::undefined();
    assert_eq!(context.heap().live_raw_globals(), 0);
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
    let (facade_val, cell_ptr) = context.scope(|context, scope| {
        let cell = context.alloc_managed(scope, EngineCell::new(77, &drops));
        let no_gc = context.no_gc();
        let fv = FacadeValue::from_gc(context.heap(), cell.get(no_gc));
        (fv, cell.cell_ptr())
    });

    assert!(facade_val.is_object());
    assert_eq!(facade_val.ref_count(), Some(1));
    assert_eq!(context.heap().live_raw_globals(), 1);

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
    assert!(context.heap().is_live(cell_ptr));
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
        assert_eq!(facade_obj.cell_ptr(no_gc), Some(cell_ptr));
    }

    // Dropping handles decrements refcount without `&mut Context`; zero triggers collection & reuse.
    let slots_before = context.heap().raw_global_slot_count();
    drop(widened);
    drop(facade_clone);
    drop(facade_obj);
    assert_eq!(facade_val.ref_count(), Some(1));
    drop(facade_val);
    assert_eq!(context.heap().live_raw_globals(), 0);

    context.collect_heap();
    assert!(context.verify_heap().is_ok());
    assert!(!context.heap().is_live(cell_ptr));
    assert_eq!(drops.load(Ordering::Relaxed), 1);

    // A fresh FacadeObject reuses the freed RawGlobalSlot without growing slab capacity.
    let reused = context.scope(|context, scope| {
        let next = context.alloc_managed(scope, EngineCell::new(88, &drops));
        FacadeObject::from_gc(context.heap(), next.get(context.no_gc()))
    });
    assert_eq!(context.heap().live_raw_globals(), 1);
    assert_eq!(context.heap().raw_global_slot_count(), slots_before);
    drop(reused);
    context.collect_heap();
    assert_eq!(drops.load(Ordering::Relaxed), 2);
}
