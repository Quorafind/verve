//! Unit tests for J1-3 additions: `RawGlobalSlot`, `ManagedCell<T>`, `HeapWeakMap`, and zeal/verify.

#![forbid(unsafe_code)]

use core::mem::{align_of, offset_of, size_of};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use crate::{
    CELL_ALIGN, GlobalSlot, Heap, HeapValue, HeapWeakMap, ManagedCell, Member, RawGlobalSlot,
    RawValue, Value, WeakMember, clone_raw_global, drop_raw_global, managed_shape,
    raw_global_value,
};

struct DropCounter(Arc<AtomicUsize>);

impl Drop for DropCounter {
    fn drop(&mut self) {
        self.0.fetch_add(1, Ordering::Relaxed);
    }
}

#[derive(boa_heap::Trace)]
struct ManagedNode {
    id: u64,
    next: Member<ManagedCell<ManagedNode>>,
    extra: HeapValue,
    weak: WeakMember<ManagedCell<ManagedNode>>,
    #[boa_heap(ignore)]
    payload: Vec<u8>,
    #[boa_heap(ignore)]
    _drop_counter: DropCounter,
}

impl ManagedNode {
    fn new(id: u64, drops: &Arc<AtomicUsize>) -> Self {
        Self {
            id,
            next: Member::null(),
            extra: HeapValue::undefined(),
            weak: WeakMember::empty(),
            payload: vec![u8::try_from(id % 251).expect("fits in u8"); 32],
            _drop_counter: DropCounter(Arc::clone(drops)),
        }
    }
}

#[test]
fn raw_global_slot_alignment_48bit_refcount_reuse_and_gc_rooting() {
    assert_eq!(size_of::<RawGlobalSlot>(), 8);
    assert_eq!(align_of::<GlobalSlot>(), CELL_ALIGN);
    assert_eq!(offset_of!(GlobalSlot, count), 0);

    let drops = Arc::new(AtomicUsize::new(0));
    let mut heap = Heap::new();
    let (slot, cell_ptr) = heap.scope(|heap, scope| {
        let node = heap.alloc_managed(scope, ManagedNode::new(7, &drops));
        let raw = node.get(heap.no_gc()).to_raw_value();
        let slot = heap.alloc_raw_global(raw);
        (slot, node.cell_ptr())
    });

    assert_eq!(slot.addr() % CELL_ALIGN, 0);
    assert!(slot.addr() < (1usize << 48));
    let bits = slot.to_tagged_object_bits().expect("48-bit aligned slot");
    assert_eq!(RawGlobalSlot::from_tagged_object_bits(bits), Some(slot));
    assert_eq!(
        RawGlobalSlot::from_tagged_object_bits(RawValue::from_i32(1).to_bits()),
        None
    );
    assert_eq!(RawGlobalSlot::from_tagged_object_bits(0), None);
    assert_eq!(
        RawGlobalSlot::from_tagged_object_bits(boa_jit_abi::OBJECT_TAG | 0x1003),
        None
    );

    assert_eq!(heap.live_raw_globals(), 1);
    assert_eq!(slot.ref_count(), 1);
    let cloned = clone_raw_global(slot);
    assert_eq!(cloned, slot);
    assert_eq!(slot.ref_count(), 2);
    assert_eq!(
        raw_global_value(slot),
        cell_ptr.to_raw_value().expect("48-bit cell")
    );

    // Grow past one 256-slot chunk and verify existing slot address stays immobile.
    let initial_addr = slot.addr();
    let mut bulk = Vec::with_capacity(300);
    for i in 0..300i32 {
        bulk.push(heap.alloc_raw_global(RawValue::from_i32(i)));
    }
    assert_eq!(slot.addr(), initial_addr);
    assert_eq!(heap.live_raw_globals(), 301);

    heap.collect_auto();
    assert!(heap.verify_auto().is_ok());
    assert!(heap.is_live(cell_ptr));
    assert_eq!(drops.load(Ordering::Relaxed), 0);

    for s in bulk {
        assert_eq!(drop_raw_global(s), 0);
        assert_eq!(s.get_raw(), RawValue::HOLE);
    }
    assert_eq!(drop_raw_global(cloned), 1);
    heap.collect_auto();
    assert!(heap.is_live(cell_ptr));

    // Dropping the final reference clears value to HOLE, lets GC collect the node, and frees slot.
    assert_eq!(drop_raw_global(slot), 0);
    assert_eq!(slot.get_raw(), RawValue::HOLE);
    assert_eq!(heap.live_raw_globals(), 0);
    let slots_before_reuse = heap.raw_global_slot_count();

    heap.collect_auto();
    assert!(heap.verify_auto().is_ok());
    assert!(!heap.is_live(cell_ptr));
    assert_eq!(drops.load(Ordering::Relaxed), 1);

    // New allocation reuses a freed slot without increasing slab slot count.
    let reused = heap.alloc_raw_global(RawValue::from_bool(true));
    assert_eq!(heap.raw_global_slot_count(), slots_before_reuse);
    assert_eq!(reused.get_raw(), RawValue::TRUE);
    reused.set_raw(RawValue::from_i32(99));
    assert_eq!(reused.get_raw(), RawValue::from_i32(99));
    assert_eq!(reused.dec_ref(), 0);
}

#[test]
fn managed_cell_derive_trace_graph_cycles_and_exact_drop() {
    let drops = Arc::new(AtomicUsize::new(0));
    let mut heap = Heap::new();

    let (root_global, child_ptr, cycle_first_ptr, cycle_second_ptr, weak_dead_ptr) =
        heap.scope(|heap, scope| {
            let root = heap.alloc_managed(scope, ManagedNode::new(1, &drops));
            let child = heap.alloc_managed(scope, ManagedNode::new(2, &drops));
            let weak_dead = heap.alloc_managed(scope, ManagedNode::new(3, &drops));
            let cycle_first = heap.alloc_managed(scope, ManagedNode::new(4, &drops));
            let cycle_second = heap.alloc_managed(scope, ManagedNode::new(5, &drops));

            {
                let no_gc = heap.no_gc();
                let r = root.get(no_gc);
                let c = child.get(no_gc);
                let cf = cycle_first.get(no_gc);
                let cs = cycle_second.get(no_gc);

                assert_eq!(
                    r.as_ref().header().shape().kind.name,
                    managed_shape::<ManagedNode>().kind.name
                );
                r.as_ref().value().next.set(r, c, heap);
                r.as_ref().value().extra.set(r, Value::from_i32(42), heap);
                r.as_ref().value().weak.set(Some(weak_dead.get(no_gc)));

                // Two-node cycle + self-cycle that will become unreachable after scope exit.
                cf.as_ref().value().next.set(cf, cs, heap);
                cs.as_ref().value().next.set(cs, cf, heap);
                cf.as_ref().value().extra.set(cf, cf.to_value(), heap);
            }

            let g_root = heap.make_global(root.get(heap.no_gc()));
            (
                g_root,
                child.cell_ptr(),
                cycle_first.cell_ptr(),
                cycle_second.cell_ptr(),
                weak_dead.cell_ptr(),
            )
        });

    heap.collect_auto();
    assert!(heap.verify_auto().is_ok());
    assert!(heap.is_live(root_global.cell_ptr()));
    assert!(heap.is_live(child_ptr));
    assert!(!heap.is_live(weak_dead_ptr));
    assert!(!heap.is_live(cycle_first_ptr));
    assert!(!heap.is_live(cycle_second_ptr));
    assert_eq!(drops.load(Ordering::Relaxed), 3);

    {
        let no_gc = heap.no_gc();
        let r = root_global.get(no_gc).as_ref().value();
        assert_eq!(r.id, 1);
        assert_eq!(r.payload.len(), 32);
        assert_eq!(r.extra.get(no_gc).as_i32(), Some(42));
        assert!(r.weak.is_empty());
        assert_eq!(r.next.get(no_gc).map(|c| c.as_ref().value().id), Some(2));
    }

    // Raw managed allocation without Scope is reclaimed and finalized on next GC.
    let raw_ptr = heap.alloc_managed_raw(ManagedNode::new(99, &drops));
    assert!(heap.is_live(raw_ptr));
    heap.collect_auto();
    assert!(!heap.is_live(raw_ptr));
    assert_eq!(drops.load(Ordering::Relaxed), 4);

    // Dropping the heap finalizes all remaining live managed cells without leaking.
    drop(root_global);
    drop(heap);
    assert_eq!(drops.load(Ordering::Relaxed), 6);
}

#[test]
fn heap_weak_map_keeps_live_key_values_clears_dead_and_chains_ephemerons() {
    let drops = Arc::new(AtomicUsize::new(0));
    let mut heap = Heap::new();

    let (g_map, g_k1, ptrs) = heap.scope(|heap, scope| {
        let map = heap.alloc_managed(scope, HeapWeakMap::new());
        let k1 = heap.alloc_managed(scope, ManagedNode::new(1, &drops));
        let k2 = heap.alloc_managed(scope, ManagedNode::new(2, &drops));
        let k3 = heap.alloc_managed(scope, ManagedNode::new(3, &drops));
        let leaf = heap.alloc_managed(scope, ManagedNode::new(4, &drops));
        let dead_key = heap.alloc_managed(scope, ManagedNode::new(5, &drops));
        let dead_val = heap.alloc_managed(scope, ManagedNode::new(6, &drops));
        let scalar_key = heap.alloc_managed(scope, ManagedNode::new(7, &drops));

        {
            let no_gc = heap.no_gc();
            let wm = map.get(no_gc).as_ref().value();
            // Insert chain in reverse order to force multi-round ephemeron fixed-point marking.
            assert_eq!(
                wm.insert(k3.cell_ptr(), leaf.get(no_gc).to_raw_value()),
                None
            );
            assert_eq!(wm.insert(k2.cell_ptr(), k3.get(no_gc).to_raw_value()), None);
            assert_eq!(wm.insert(k1.cell_ptr(), k2.get(no_gc).to_raw_value()), None);
            assert_eq!(
                wm.insert(dead_key.cell_ptr(), dead_val.get(no_gc).to_raw_value()),
                None
            );
            assert_eq!(
                wm.insert(scalar_key.cell_ptr(), RawValue::from_i32(777)),
                None
            );
            // Updating an existing key returns its previous value.
            assert_eq!(
                wm.insert(scalar_key.cell_ptr(), RawValue::from_i32(888)),
                Some(RawValue::from_i32(777))
            );
            assert_eq!(wm.get(scalar_key.cell_ptr()), Some(RawValue::from_i32(888)));
            assert!(wm.contains_key(k1.cell_ptr()));
            assert_eq!(wm.len(), 5);
        }

        let no_gc = heap.no_gc();
        (
            heap.make_global(map.get(no_gc)),
            heap.make_global(k1.get(no_gc)),
            [
                k1.cell_ptr(),
                k2.cell_ptr(),
                k3.cell_ptr(),
                leaf.cell_ptr(),
                dead_key.cell_ptr(),
                dead_val.cell_ptr(),
                scalar_key.cell_ptr(),
            ],
        )
    });

    heap.collect_auto();
    assert!(heap.verify_auto().is_ok());

    // Chain k1 -> k2 -> k3 -> leaf survives; dead_key, dead_val, and scalar_key are reclaimed.
    for live in &ptrs[0..4] {
        assert!(heap.is_live(*live), "ephemeron chain cell should stay live");
    }
    for dead in &ptrs[4..7] {
        assert!(
            !heap.is_live(*dead),
            "unreachable key/val should be collected"
        );
    }
    assert_eq!(drops.load(Ordering::Relaxed), 3);

    {
        let wm = g_map.get(heap.no_gc()).as_ref().value();
        assert_eq!(wm.len(), 3);
        assert_eq!(wm.raw_slot_count(), 5);
        assert!(!wm.contains_key(ptrs[4]));
        assert_eq!(wm.get(ptrs[6]), None);
        wm.compact();
        assert_eq!(wm.raw_slot_count(), 3);
        assert_eq!(
            wm.remove(ptrs[2]),
            Some(ptrs[3].to_raw_value().expect("48-bit"))
        );
        assert_eq!(wm.len(), 2);
    }

    // Dropping k1 breaks the remaining chain k1 -> k2 and clears all entries.
    drop(g_k1);
    heap.collect_auto();
    assert!(heap.verify_auto().is_ok());
    assert!(!heap.is_live(ptrs[0]));
    assert!(!heap.is_live(ptrs[1]));
    assert!(!heap.is_live(ptrs[2]));
    assert!(!heap.is_live(ptrs[3]));
    assert_eq!(drops.load(Ordering::Relaxed), 7);
    assert!(g_map.get(heap.no_gc()).as_ref().value().is_empty());
}

#[test]
fn zeal_and_verify_on_gc_trigger_automatically_on_allocations() {
    let drops = Arc::new(AtomicUsize::new(0));
    let mut heap = Heap::new();
    heap.set_verify_on_gc(true);
    heap.set_zeal(Some(1));
    assert_eq!(heap.zeal(), Some(1));
    assert!(heap.verify_on_gc());

    heap.scope(|heap, scope| {
        let kept = heap.alloc_managed(scope, ManagedNode::new(10, &drops));
        assert_eq!(heap.stats().collections, 1);

        let transient_ptr = heap.alloc_managed_raw(ManagedNode::new(11, &drops));
        assert_eq!(heap.stats().collections, 2);
        assert!(heap.is_live(transient_ptr));

        // Next allocation triggers zeal GC, reclaiming unrooted `transient_ptr` while keeping `kept`.
        // Immix immediately recycles the freed line, so `second` may reuse `transient_ptr`'s address.
        let second = heap.alloc_managed(scope, ManagedNode::new(12, &drops));
        assert_eq!(heap.stats().collections, 3);
        assert_eq!(drops.load(Ordering::Relaxed), 1);
        assert!(second.cell_ptr() == transient_ptr || !heap.is_live(transient_ptr));
        assert_eq!(second.get(heap.no_gc()).as_ref().value().id, 12);
        assert!(heap.is_live(kept.cell_ptr()));
        assert!(heap.is_live(second.cell_ptr()));

        // A standalone collection with no subsequent reuse leaves an unrooted cell dead.
        let transient_two = heap.alloc_managed_raw(ManagedNode::new(13, &drops));
        assert_eq!(heap.stats().collections, 4);
        heap.collect_with_verify(&[]);
        assert!(!heap.is_live(transient_two));
        assert_eq!(drops.load(Ordering::Relaxed), 2);
    });

    // Switch to FullEvery(3) and confirm collections occur every 3 allocations.
    heap.set_zeal(Some(3));
    let base_collections = heap.stats().collections;
    let _ = heap.alloc_managed_raw(ManagedNode::new(20, &drops));
    assert_eq!(heap.stats().collections, base_collections);
    let _ = heap.alloc_managed_raw(ManagedNode::new(21, &drops));
    assert_eq!(heap.stats().collections, base_collections);
    let _ = heap.alloc_managed_raw(ManagedNode::new(22, &drops));
    assert_eq!(heap.stats().collections, base_collections + 1);

    // Setting zeal to Some(0) disables zeal cleanly.
    heap.set_zeal(Some(0));
    assert_eq!(heap.zeal(), None);
    let after_disable = heap.stats().collections;
    for i in 0..5u64 {
        let _ = heap.alloc_managed_raw(ManagedNode::new(30 + i, &drops));
    }
    assert_eq!(heap.stats().collections, after_disable);
}
