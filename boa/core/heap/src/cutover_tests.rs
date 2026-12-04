//! Unit tests for J1-11e cutover primitives: owner-slab routing, Immix offset-0 protection,
//! cross-CGU `CellPtr::is_managed`, `HeapWeakMap` value-drop callbacks, GC epoch, and thresholds.

#![forbid(unsafe_code)]

use core::any::TypeId;
use core::cell::RefCell;
use core::mem::size_of;

use crate::{
    BLOCK_MASK, CELL_ALIGN, CellHeader, CellKind, CellPtr, CellShape, CellSpace, GcKind, Heap,
    HeapConfig, HeapWeakMap, IMMIX_HEADER_BYTES, LARGE_THRESHOLD, LINE_SIZE, ManagedCell, RawValue,
    SizeRule, VerifyError, Visitor, cell_header_payload_offset, cell_ptr_from_raw_value,
    clone_raw_weak, collection_epoch, collection_epoch_ptr, drop_raw_global, drop_raw_weak,
    managed_shape, mark_dirty_cell, raw_global_cell_ptr, raw_global_equals, raw_global_from_cell,
    raw_value_slot_ref, raw_weak_cell_ptr, raw_weak_from_cell, untyped_cell_type_id,
};

#[derive(boa_heap::Trace)]
struct SmallManaged {
    id: u64,
}

#[derive(boa_heap::Trace)]
struct OtherManaged {
    code: u32,
}

#[derive(boa_heap::Trace)]
struct MediumManaged {
    id: u64,
    #[boa_heap(ignore)]
    pad: [u8; 512],
}

#[derive(boa_heap::Trace)]
struct ExactLineManaged {
    #[boa_heap(ignore)]
    bytes: [u8; LINE_SIZE - CELL_ALIGN],
}

#[derive(boa_heap::Trace)]
struct LargeManaged {
    id: u64,
    #[boa_heap(ignore)]
    blob: [u8; 10 * 1024],
}

#[repr(C)]
struct RawCell {
    header: CellHeader,
    id: u64,
}

static RAW_UNTYPED_KIND: CellKind = CellKind {
    name: "CutoverRawUntyped",
    size: SizeRule::Fixed(size_of::<RawCell>()),
    trace: |_, _| {},
    finalize: None,
    type_id: untyped_cell_type_id,
};
static RAW_UNTYPED_SHAPE: CellShape = CellShape {
    kind: &RAW_UNTYPED_KIND,
};

static RAW_COLLIDING_KIND: CellKind = CellKind {
    name: "CutoverRawColliding",
    size: SizeRule::Fixed(size_of::<RawCell>()),
    trace: |_, _| {},
    finalize: None,
    type_id: TypeId::of::<SmallManaged>,
};
static RAW_COLLIDING_SHAPE: CellShape = CellShape {
    kind: &RAW_COLLIDING_KIND,
};

fn alloc_all_three_spaces(heap: &mut Heap, seed: u64) -> (CellPtr, CellPtr, CellPtr) {
    assert!(size_of::<ManagedCell<LargeManaged>>() > LARGE_THRESHOLD);
    let immix = heap.alloc_managed_raw(SmallManaged { id: seed });
    let large = heap.alloc_managed_raw(LargeManaged {
        id: seed + 1,
        blob: [0xAB; 10 * 1024],
    });
    let perm = heap.alloc_perm(
        managed_shape::<SmallManaged>(),
        ManagedCell::new(SmallManaged { id: seed + 2 }),
    );
    assert_eq!(heap.space_of(immix), Some(CellSpace::Immix));
    assert_eq!(heap.space_of(large), Some(CellSpace::Large));
    assert_eq!(heap.space_of(perm), Some(CellSpace::Perm));
    let large_ref = heap
        .cell_ref(large)
        .expect("large cell live")
        .downcast_ref::<ManagedCell<LargeManaged>>(managed_shape::<LargeManaged>())
        .expect("LargeManaged");
    assert_eq!(large_ref.value().blob[0], 0xAB);
    (immix, large, perm)
}

#[test]
fn dual_heaps_after_move_route_raw_global_from_cell_across_all_spaces() {
    let hdr = CellHeader::new(managed_shape::<SmallManaged>());
    assert!(!hdr.has_prefix_slab());
    let prefixed = hdr.with_prefix_slab();
    assert!(prefixed.has_prefix_slab());
    assert!(!prefixed.is_forwarded());
    assert!(core::ptr::eq(prefixed.shape(), hdr.shape()));

    let mut heap_a = Heap::new();
    let mut heap_b = Heap::new();
    let cells_a = alloc_all_three_spaces(&mut heap_a, 100);
    let cells_b = alloc_all_three_spaces(&mut heap_b, 200);

    // Move both heaps to the Rust heap and back to stack to verify `Box<GlobalSlab>` stability.
    let boxed_a = Box::new(heap_a);
    let boxed_b = Box::new(heap_b);
    let mut heap_a = *boxed_a;
    let mut heap_b = *boxed_b;

    let slots_a = [
        raw_global_from_cell(cells_a.0),
        raw_global_from_cell(cells_a.1),
        raw_global_from_cell(cells_a.2),
    ];
    assert_eq!(heap_a.live_raw_globals(), 3);
    assert_eq!(heap_b.live_raw_globals(), 0);

    let slots_b = [
        raw_global_from_cell(cells_b.0),
        raw_global_from_cell(cells_b.1),
        raw_global_from_cell(cells_b.2),
    ];
    assert_eq!(heap_a.live_raw_globals(), 3);
    assert_eq!(heap_b.live_raw_globals(), 3);

    for (slot, cell) in slots_a.iter().zip([cells_a.0, cells_a.1, cells_a.2]) {
        assert_eq!(raw_global_cell_ptr(*slot), Some(cell));
        assert_eq!(cell_ptr_from_raw_value(slot.get_raw()), Some(cell));
    }
    let dup_a0 = raw_global_from_cell(cells_a.0);
    assert_eq!(heap_a.live_raw_globals(), 4);
    assert!(raw_global_equals(slots_a[0], slots_a[0]));
    assert!(raw_global_equals(slots_a[0], dup_a0));
    assert!(!raw_global_equals(slots_a[0], slots_a[1]));
    assert!(!raw_global_equals(slots_a[0], slots_b[0]));
    assert_eq!(cell_ptr_from_raw_value(RawValue::from_i32(7)), None);
    assert_eq!(cell_ptr_from_raw_value(RawValue::HOLE), None);

    assert!(heap_a.verify_auto().is_ok());
    assert!(heap_b.verify_auto().is_ok());
    heap_a.collect_auto();
    heap_b.collect_auto();
    assert!(heap_a.is_live(cells_a.0) && heap_a.is_live(cells_a.1));
    assert!(heap_b.is_live(cells_b.0) && heap_b.is_live(cells_b.1));

    assert_eq!(drop_raw_global(dup_a0), 0);
    for slot in slots_a {
        assert_eq!(drop_raw_global(slot), 0);
        assert_eq!(raw_global_cell_ptr(slot), None);
    }
    for slot in slots_b {
        assert_eq!(drop_raw_global(slot), 0);
    }
    assert_eq!(heap_a.live_raw_globals(), 0);
    assert_eq!(heap_b.live_raw_globals(), 0);

    heap_a.collect_auto();
    heap_b.collect_auto();
    assert!(heap_a.verify_auto().is_ok());
    assert!(heap_b.verify_auto().is_ok());
    assert!(!heap_a.is_live(cells_a.0) && !heap_a.is_live(cells_a.1));
    assert!(!heap_b.is_live(cells_b.0) && !heap_b.is_live(cells_b.1));
}

#[test]
fn immix_offset_zero_survives_line_reuse_and_overflow() {
    assert_eq!(size_of::<ManagedCell<ExactLineManaged>>(), LINE_SIZE);
    let mut heap = Heap::with_config(HeapConfig {
        gc_threshold_bytes: 64 * 1024,
        max_pooled_blocks: 4,
        growth_factor_percent: 200,
    });
    heap.set_verify_on_gc(true);

    // 1. Free only line 0 of block 0 while pinning lines 1..128 (so block 0 has only 240B free).
    let kept_lines = heap.scope(|heap, scope| {
        let dead_line0 = heap.alloc_managed_raw(SmallManaged { id: 0 });
        assert_eq!(dead_line0.addr() & !BLOCK_MASK, IMMIX_HEADER_BYTES);
        // Advance past line 0 into line 1 before pinning lines 1..128 with 256B cells.
        let _pad_line0 = heap.alloc_managed_raw(SmallManaged { id: 1 });
        let mut kept = Vec::new();
        for i in 1..128u64 {
            let cell = heap.alloc_managed(
                scope,
                ExactLineManaged {
                    bytes: [u8::try_from(i % 251).expect("u8"); LINE_SIZE - CELL_ALIGN],
                },
            );
            assert!(cell.cell_ptr().addr() & !BLOCK_MASK >= IMMIX_HEADER_BYTES);
            kept.push(heap.make_global(cell.get(heap.no_gc())));
        }
        kept
    });
    heap.collect_with_verify(&[]);

    // Reusing line 0 for a small cell lands at offset `IMMIX_HEADER_BYTES` (never offset 0..16).
    let reused_line0 = heap.alloc_managed_raw(SmallManaged { id: 99 });
    assert_eq!(reused_line0.addr() & !BLOCK_MASK, IMMIX_HEADER_BYTES);

    // Requesting a 256B cell when only < 240B remain in line 0 must advance cleanly without
    // overwriting the 16B block header or panicking.
    let extra_line = heap.alloc_managed_raw(ExactLineManaged {
        bytes: [0x7E; LINE_SIZE - CELL_ALIGN],
    });
    assert!(extra_line.addr() & !BLOCK_MASK >= IMMIX_HEADER_BYTES);
    assert_eq!(
        heap.cell_ref(extra_line)
            .expect("extra live")
            .downcast_ref::<ManagedCell<ExactLineManaged>>(managed_shape::<ExactLineManaged>())
            .expect("ExactLineManaged")
            .value()
            .bytes[0],
        0x7E
    );
    let extra_slot = raw_global_from_cell(extra_line);
    assert_eq!(heap.live_raw_globals(), 1);
    assert_eq!(drop_raw_global(extra_slot), 0);

    // 2. Force the overflow allocation path (> LINE_SIZE, <= LARGE_THRESHOLD) when current bump
    //    cannot fit 528B: the fresh overflow block must also start at `IMMIX_HEADER_BYTES`.
    let mut pad_guards = Vec::new();
    for _ in 0..126 {
        let c = heap.alloc_managed_raw(ExactLineManaged {
            bytes: [0x22; LINE_SIZE - CELL_ALIGN],
        });
        pad_guards.push(c);
    }
    let overflow = heap.alloc_managed_raw(MediumManaged {
        id: 55,
        pad: [0x33; 512],
    });
    assert_eq!(overflow.addr() & !BLOCK_MASK, IMMIX_HEADER_BYTES);
    assert_eq!(
        heap.cell_ref(overflow)
            .expect("overflow live")
            .downcast_ref::<ManagedCell<MediumManaged>>(managed_shape::<MediumManaged>())
            .expect("MediumManaged")
            .value()
            .pad[0],
        0x33
    );
    let overflow_slot = raw_global_from_cell(overflow);
    assert_eq!(heap.live_raw_globals(), 1);
    drop(kept_lines);
    assert_eq!(drop_raw_global(overflow_slot), 0);
    heap.collect_with_verify(&[]);
}

#[test]
fn immix_offset_zero_survives_pool_reuse_and_move_all() {
    let mut heap = Heap::with_config(HeapConfig {
        gc_threshold_bytes: 64 * 1024,
        max_pooled_blocks: 4,
        growth_factor_percent: 200,
    });
    heap.set_verify_on_gc(true);

    // Fill blocks and reclaim them into the free pool so subsequent allocations reuse pooled blocks.
    for i in 0..400u64 {
        let _ = heap.alloc_managed_raw(MediumManaged {
            id: i,
            pad: [0x11; 512],
        });
    }
    heap.collect_with_verify(&[]);

    heap.set_move_all(true);
    let roots = heap.scope(|heap, scope| {
        let mut out = Vec::new();
        for i in 0..300u64 {
            let c = heap.alloc_managed(scope, SmallManaged { id: i });
            assert!(c.cell_ptr().addr() & !BLOCK_MASK >= IMMIX_HEADER_BYTES);
            if i % 3 == 0 {
                out.push(heap.make_global(c.get(heap.no_gc())));
            }
        }
        out
    });

    for round in 0..4u32 {
        if round % 2 == 0 {
            heap.collect_minor_with_verify(&[]);
        } else {
            heap.collect_with_verify(&[]);
        }
        for g in &roots {
            let ptr = g.cell_ptr();
            assert!(ptr.addr() & !BLOCK_MASK >= IMMIX_HEADER_BYTES);
            let slot = raw_global_from_cell(ptr);
            assert_eq!(raw_global_cell_ptr(slot), Some(ptr));
            assert_eq!(drop_raw_global(slot), 0);
        }
        assert_eq!(heap.live_raw_globals(), 0);
    }
}

#[test]
fn cell_ptr_is_managed_distinguishes_types_unit_and_raw_cells() {
    assert_eq!(
        cell_header_payload_offset::<SmallManaged>(),
        size_of::<CellHeader>()
    );
    assert!(cell_header_payload_offset::<OtherManaged>() >= CELL_ALIGN);

    let mut heap = Heap::new();
    let cell_a = heap.alloc_managed_raw(SmallManaged { id: 1 });
    let cell_b = heap.alloc_managed_raw(OtherManaged { code: 2 });
    let cell_unit = heap.alloc_managed_raw(());
    let raw_untyped = heap.alloc_fixed(
        &RAW_UNTYPED_SHAPE,
        RawCell {
            header: CellHeader::new(&RAW_UNTYPED_SHAPE),
            id: 3,
        },
    );
    let raw_colliding = heap.alloc_fixed(
        &RAW_COLLIDING_SHAPE,
        RawCell {
            header: CellHeader::new(&RAW_COLLIDING_SHAPE),
            id: 4,
        },
    );

    assert!(cell_a.is_managed::<SmallManaged>());
    assert!(!cell_a.is_managed::<OtherManaged>());
    assert!(!cell_a.is_managed::<()>());

    assert!(cell_b.is_managed::<OtherManaged>());
    assert!(!cell_b.is_managed::<SmallManaged>());

    assert!(cell_unit.is_managed::<()>());
    assert!(!cell_unit.is_managed::<SmallManaged>());

    // Non-ManagedCell kinds must never pass `is_managed`, even for `()` or matching payload TypeId.
    assert!(!raw_untyped.is_managed::<()>());
    assert!(!raw_untyped.is_managed::<SmallManaged>());
    assert!(!raw_colliding.is_managed::<SmallManaged>());
    assert!(
        heap.verify(&[cell_a, cell_b, cell_unit, raw_untyped, raw_colliding])
            .is_ok()
    );
}

thread_local! {
    static WEAK_DROP_LOG: RefCell<Vec<RawValue>> = const { RefCell::new(Vec::new()) };
}

fn record_weak_drop(val: RawValue) {
    WEAK_DROP_LOG.with(|log| log.borrow_mut().push(val));
}

fn take_weak_drop_log() -> Vec<RawValue> {
    WEAK_DROP_LOG.with(|log| core::mem::take(&mut *log.borrow_mut()))
}

fn populate_weak_drop_fixture(
    heap: &mut Heap,
    v_str_dead: RawValue,
    v_sym_dead: RawValue,
    v_big_live: RawValue,
) -> (
    crate::Global<ManagedCell<HeapWeakMap>>,
    crate::Global<ManagedCell<SmallManaged>>,
) {
    let v_replaced = RawValue::from_string_addr(0x4000).expect("aligned string");
    let v_removed = RawValue::from_symbol_addr(0x5007).expect("tagged symbol");
    heap.scope(|heap, scope| {
        let map = heap.alloc_managed(scope, HeapWeakMap::with_value_drop(record_weak_drop));
        let k_live = heap.alloc_managed(scope, SmallManaged { id: 1 });
        let k_dead_1 = heap.alloc_managed(scope, SmallManaged { id: 2 });
        let k_dead_2 = heap.alloc_managed(scope, SmallManaged { id: 3 });
        let k_hole = heap.alloc_managed(scope, SmallManaged { id: 4 });
        let k_removed = heap.alloc_managed(scope, SmallManaged { id: 5 });

        let no_gc = heap.no_gc();
        let wm = map.get(no_gc).as_ref().value();
        // Overwriting and removing transfer old values back to the caller without calling `on_drop`.
        assert_eq!(wm.insert(k_live.cell_ptr(), v_replaced), None);
        assert_eq!(wm.insert(k_live.cell_ptr(), v_big_live), Some(v_replaced));
        assert_eq!(
            wm.insert_hashed(k_removed.cell_ptr(), 0xAA, v_removed),
            None
        );
        assert_eq!(
            wm.insert_hashed(k_removed.cell_ptr(), 0xAA, v_replaced),
            Some(v_removed)
        );
        assert_eq!(
            wm.remove_hashed(k_removed.cell_ptr(), 0xAA),
            Some(v_replaced)
        );
        assert_eq!(wm.insert(k_removed.cell_ptr(), v_removed), None);
        assert_eq!(wm.remove(k_removed.cell_ptr()), Some(v_removed));
        assert_eq!(wm.insert(k_dead_1.cell_ptr(), v_str_dead), None);
        assert_eq!(
            wm.insert_hashed(k_dead_2.cell_ptr(), 0xBB, v_sym_dead),
            None
        );
        assert_eq!(wm.insert(k_hole.cell_ptr(), RawValue::HOLE), None);
        assert!(take_weak_drop_log().is_empty());

        // Exceed `INDEX_THRESHOLD` so indexed storage is also exercised during GC cleanup.
        for i in 0..20u32 {
            let extra_k = heap.alloc_managed_raw(SmallManaged {
                id: u64::from(100 + i),
            });
            let wm = map.get(heap.no_gc()).as_ref().value();
            assert_eq!(
                wm.insert_hashed(extra_k, 0x1000 + i, RawValue::from_i32(i.cast_signed())),
                None
            );
        }

        let no_gc = heap.no_gc();
        (
            heap.make_global(map.get(no_gc)),
            heap.make_global(k_live.get(no_gc)),
        )
    })
}

#[test]
fn weak_map_value_drop_handles_gc_death_map_drop_mutations_and_moving() {
    drop(take_weak_drop_log());
    let v_str_dead = RawValue::from_string_addr(0x1000).expect("aligned string");
    let v_sym_dead = RawValue::from_symbol_addr(0x2003).expect("tagged symbol");
    let v_big_live = RawValue::from_bigint_addr(0x3000).expect("aligned bigint");

    let mut heap = Heap::new();
    heap.set_move_all(true);
    heap.set_verify_on_gc(true);
    let (g_map, g_live_key) =
        populate_weak_drop_fixture(&mut heap, v_str_dead, v_sym_dead, v_big_live);

    // Minor GC moves live entries without firing `on_drop`, and fires `on_drop` once per dead key.
    heap.collect_minor_with_verify(&[]);
    let dropped_minor = take_weak_drop_log();
    assert_eq!(dropped_minor.len(), 22);
    assert!(dropped_minor.contains(&v_str_dead));
    assert!(dropped_minor.contains(&v_sym_dead));
    assert!(!dropped_minor.contains(&v_big_live));
    assert!(!dropped_minor.contains(&RawValue::HOLE));

    // A subsequent full GC moves `g_map` again; cleared dead keys must never drop twice.
    heap.collect_with_verify(&[]);
    assert!(take_weak_drop_log().is_empty());
    assert_eq!(
        g_map
            .get(heap.no_gc())
            .as_ref()
            .value()
            .get(g_live_key.cell_ptr()),
        Some(v_big_live)
    );

    // Reclaiming the map itself drops the remaining live entry once via `HeapWeakMap::drop`.
    drop(g_map);
    heap.collect_with_verify(&[]);
    assert_eq!(take_weak_drop_log(), vec![v_big_live]);
    drop(g_live_key);

    // Dropping the entire heap also finalizes surviving `HeapWeakMap` entries once.
    let v_teardown = RawValue::from_string_addr(0x6000).expect("aligned string");
    let live_map = heap.scope(|heap, scope| {
        let map = heap.alloc_managed(scope, HeapWeakMap::with_value_drop(record_weak_drop));
        let key = heap.alloc_managed(scope, SmallManaged { id: 999 });
        let no_gc = heap.no_gc();
        let _ = map
            .get(no_gc)
            .as_ref()
            .value()
            .insert(key.cell_ptr(), v_teardown);
        (
            heap.make_global(map.get(no_gc)),
            heap.make_global(key.get(no_gc)),
        )
    });
    drop(heap);
    assert_eq!(take_weak_drop_log(), vec![v_teardown]);
    drop(live_map);
}

#[test]
fn collection_epoch_monotonic_and_should_collect_budget_and_zeal() {
    assert_eq!(collection_epoch_ptr(), collection_epoch_ptr());

    let mut heap = Heap::with_config(HeapConfig {
        gc_threshold_bytes: 256,
        ..HeapConfig::default()
    });
    let mut peer = Heap::new();
    let e0 = collection_epoch();
    assert!(!heap.should_collect());

    for i in 0..20u64 {
        let _ = heap.alloc_managed_raw(SmallManaged { id: i });
    }
    assert!(heap.should_collect());
    heap.collect_minor_auto();
    assert_eq!(collection_epoch(), e0 + 1);
    assert!(!heap.should_collect());

    heap.collect_auto();
    assert_eq!(collection_epoch(), e0 + 2);

    peer.collect_minor_auto();
    assert_eq!(collection_epoch(), e0 + 3);

    // Zeal integration: `should_collect()` reflects `will_trigger_zeal()` before the triggering alloc.
    heap.set_zeal(Some(1));
    assert!(heap.will_trigger_zeal());
    assert!(heap.should_collect());

    heap.set_zeal(Some(3));
    assert!(!heap.will_trigger_zeal());
    assert!(!heap.should_collect());
    let _ = heap.alloc_managed_raw(SmallManaged { id: 100 });
    assert!(!heap.should_collect());
    let _ = heap.alloc_managed_raw(SmallManaged { id: 101 });
    assert!(heap.will_trigger_zeal());
    assert!(heap.should_collect());
    let _ = heap.alloc_managed_raw(SmallManaged { id: 102 });
    assert_eq!(collection_epoch(), e0 + 4);
    assert!(!heap.should_collect());

    heap.set_zeal(None);
    assert!(!heap.will_trigger_zeal());
    assert!(!heap.should_collect());
}

#[test]
fn raw_weak_slot_clears_on_death_relocates_on_move_all_and_reuses() {
    use core::cell::Cell;

    let mut heap = Heap::new();
    heap.set_verify_on_gc(true);
    heap.set_move_all(true);

    let survivor = heap.alloc_managed_raw(SmallManaged { id: 10 });
    let ephemeral = heap.alloc_managed_raw(SmallManaged { id: 20 });
    let root_slot = Cell::new(survivor.to_raw_value().expect("survivor raw"));

    let weak_live = raw_weak_from_cell(survivor);
    let weak_live_clone = clone_raw_weak(weak_live);
    let weak_dead = raw_weak_from_cell(ephemeral);
    assert_eq!(heap.live_raw_weaks(), 2);
    assert_eq!(raw_weak_cell_ptr(weak_live), Some(survivor));
    assert_eq!(raw_weak_cell_ptr(weak_dead), Some(ephemeral));

    // Full moving GC via `collect_with_roots_visitor`: relocates `root_slot` and `weak_live`,
    // clears `weak_dead`.
    let mut rv = Visitor::new();
    rv.visit_raw_value_slot(raw_value_slot_ref(&root_slot));
    heap.collect_with_roots_visitor(&rv);

    let relocated = cell_ptr_from_raw_value(root_slot.get()).expect("relocated survivor");
    assert_ne!(relocated, survivor);
    assert_eq!(raw_weak_cell_ptr(weak_live), Some(relocated));
    assert_eq!(raw_weak_cell_ptr(weak_live_clone), Some(relocated));
    assert_eq!(raw_weak_cell_ptr(weak_dead), None);

    // Releasing weak handles decrements refcounts and allows slot reuse on later allocations.
    assert_eq!(drop_raw_weak(weak_dead), 0);
    assert_eq!(drop_raw_weak(weak_live), 1);
    assert_eq!(drop_raw_weak(weak_live_clone), 0);
    assert_eq!(heap.live_raw_weaks(), 0);

    let reused = raw_weak_from_cell(relocated);
    assert_eq!(raw_weak_cell_ptr(reused), Some(relocated));
    assert_eq!(drop_raw_weak(reused), 0);
    assert!(heap.verify_with_visitor(&rv).is_ok());
}

#[derive(boa_heap::Trace)]
struct CellSlotHolder {
    value_cell: core::cell::Cell<crate::HeapValue>,
    opt_cell: core::cell::Cell<Option<crate::HeapValue>>,
    weak_live: core::cell::Cell<crate::WeakSlot>,
    weak_dead: core::cell::Cell<crate::WeakSlot>,
    raw_pinned: core::cell::Cell<RawValue>,
}

fn read_cell_heap_value(cell: &core::cell::Cell<crate::HeapValue>) -> RawValue {
    let val = cell.take();
    let raw = val.raw();
    cell.set(val);
    raw
}

fn read_small_managed_id(heap: &Heap, ptr: CellPtr) -> u64 {
    heap.cell_ref(ptr)
        .expect("SmallManaged live")
        .downcast_ref::<ManagedCell<SmallManaged>>(managed_shape::<SmallManaged>())
        .expect("SmallManaged")
        .value()
        .id
}

#[test]
fn cell_in_place_trace_relocates_nested_slots_under_move_all() {
    use core::cell::Cell;

    let mut heap = Heap::new();
    heap.set_verify_on_gc(true);
    heap.set_move_all(true);

    let (g_holder, g_weak_target, old) = heap.scope(|heap, scope| {
        let a = heap.alloc_managed(scope, SmallManaged { id: 101 });
        let b = heap.alloc_managed(scope, SmallManaged { id: 202 });
        let c = heap.alloc_managed(scope, SmallManaged { id: 303 });
        let dead = heap.alloc_managed(scope, SmallManaged { id: 404 });
        let pinned = heap.alloc_managed(scope, SmallManaged { id: 505 });

        let no_gc = heap.no_gc();
        let holder = heap.alloc_managed(
            scope,
            CellSlotHolder {
                value_cell: Cell::new(crate::HeapValue::new(a.get(no_gc).to_value())),
                opt_cell: Cell::new(Some(crate::HeapValue::new(b.get(no_gc).to_value()))),
                weak_live: Cell::new(crate::WeakSlot::new(Some(c.cell_ptr()))),
                weak_dead: Cell::new(crate::WeakSlot::new(Some(dead.cell_ptr()))),
                raw_pinned: Cell::new(pinned.cell_ptr().to_raw_value().expect("pinned raw")),
            },
        );
        let no_gc = heap.no_gc();
        let old = [
            holder.cell_ptr(),
            a.cell_ptr(),
            b.cell_ptr(),
            c.cell_ptr(),
            pinned.cell_ptr(),
        ];
        (
            heap.make_global(holder.get(no_gc)),
            heap.make_global(c.get(no_gc)),
            old,
        )
    });

    heap.collect_minor_with_verify(&[]);
    heap.collect_with_verify(&[]);

    assert_ne!(g_holder.cell_ptr(), old[0]);
    let holder = g_holder.get(heap.no_gc()).as_ref().value();

    let new_a =
        cell_ptr_from_raw_value(read_cell_heap_value(&holder.value_cell)).expect("relocated a");
    assert_ne!(new_a, old[1]);
    assert_eq!(read_small_managed_id(&heap, new_a), 101);

    let opt = holder.opt_cell.take();
    let new_b = cell_ptr_from_raw_value(opt.as_ref().expect("opt some").raw()).expect("b");
    holder.opt_cell.set(opt);
    assert_ne!(new_b, old[2]);
    assert_eq!(read_small_managed_id(&heap, new_b), 202);

    let weak_live = holder.weak_live.take();
    let new_c = weak_live.get().expect("weak live surviving");
    holder.weak_live.set(weak_live);
    assert_ne!(new_c, old[3]);
    assert_eq!(new_c, g_weak_target.cell_ptr());

    let weak_dead = holder.weak_dead.take();
    assert_eq!(weak_dead.get(), None);
    holder.weak_dead.set(weak_dead);

    assert_eq!(
        cell_ptr_from_raw_value(holder.raw_pinned.get()),
        Some(old[4])
    );
    assert!(heap.verify_auto().is_ok());
}

struct NonTracePayload(u32);

#[derive(boa_heap::Trace)]
#[boa_heap(empty)]
struct EmptyTracedGeneric<T> {
    inner: T,
    payload: NonTracePayload,
}

#[derive(boa_heap::Trace)]
#[boa_heap(empty)]
enum EmptyTracedEnum<T> {
    First(T),
    Second { payload: NonTracePayload },
}

trait AssocTrait {
    type Item;
}

struct HeapValueAssoc;
impl AssocTrait for HeapValueAssoc {
    type Item = crate::HeapValue;
}

#[derive(boa_heap::Trace)]
struct AssocHolder<A: AssocTrait> {
    item: A::Item,
    opt: Option<A::Item>,
}

fn assert_trace_impl<T: crate::Trace + ?Sized>() {}

#[test]
fn heap_trace_extended_std_and_feature_impls() {
    use core::cell::OnceCell;
    use core::num::{NonZeroI8, NonZeroU64};
    use core::sync::atomic::AtomicUsize;
    use core::time::Duration;
    use std::borrow::Cow;
    use std::collections::{BinaryHeap, LinkedList};
    use std::path::{Path, PathBuf};
    use std::rc::Rc;
    use std::time::{Instant, SystemTime};

    assert_trace_impl::<EmptyTracedGeneric<NonTracePayload>>();
    assert_trace_impl::<EmptyTracedEnum<NonTracePayload>>();
    assert_trace_impl::<str>();
    assert_trace_impl::<&'static NonTracePayload>();
    assert_trace_impl::<Cow<'static, str>>();
    assert_trace_impl::<TypeId>();
    assert_trace_impl::<Path>();
    assert_trace_impl::<PathBuf>();
    assert_trace_impl::<NonZeroI8>();
    assert_trace_impl::<NonZeroU64>();
    assert_trace_impl::<AtomicUsize>();
    assert_trace_impl::<OnceCell<crate::HeapValue>>();
    assert_trace_impl::<(Instant, SystemTime, Duration, Rc<str>)>();
    assert_trace_impl::<BinaryHeap<u32>>();
    assert_trace_impl::<LinkedList<crate::HeapValue>>();
    assert_trace_impl::<(u8, u8, u8, u8, u8, u8, u8, u8, u8, u8, u8, u8)>();
    assert_trace_impl::<fn(u8, u8, u8, u8, u8, u8, u8, u8, u8, u8, u8, u8) -> u8>();
    #[cfg(feature = "thin-vec")]
    assert_trace_impl::<thin_vec::ThinVec<crate::HeapValue>>();
    #[cfg(feature = "arrayvec")]
    assert_trace_impl::<arrayvec::ArrayVec<crate::HeapValue, 4>>();
    #[cfg(feature = "boa_string")]
    assert_trace_impl::<boa_string::JsString>();
    #[cfg(feature = "icu")]
    {
        assert_trace_impl::<icu_locale_core::Locale>();
        assert_trace_impl::<icu_locale_core::LanguageIdentifier>();
    }
    #[cfg(feature = "either")]
    assert_trace_impl::<either::Either<crate::HeapValue, u32>>();
}

#[test]
fn heap_trace_empty_and_assoc_types_relocate_under_move_all() {
    let mut heap = Heap::new();
    heap.set_move_all(true);
    heap.set_verify_on_gc(true);

    let (g_assoc, old_target) = heap.scope(|heap, scope| {
        let target = heap.alloc_managed(scope, SmallManaged { id: 777 });
        let empty = EmptyTracedGeneric {
            inner: NonTracePayload(1),
            payload: NonTracePayload(2),
        };
        assert_eq!(empty.inner.0 + empty.payload.0, 3);
        let empty_a = EmptyTracedEnum::First(NonTracePayload(3));
        let empty_b = EmptyTracedEnum::Second::<NonTracePayload> {
            payload: NonTracePayload(4),
        };
        let sum = match (&empty_a, &empty_b) {
            (EmptyTracedEnum::First(a), EmptyTracedEnum::Second { payload: b }) => a.0 + b.0,
            _ => 0,
        };
        assert_eq!(sum, 7);
        let mut vis = Visitor::new();
        crate::Trace::trace(&empty, &mut vis);
        crate::Trace::trace(&empty_a, &mut vis);
        crate::Trace::trace(&empty_b, &mut vis);
        assert!(vis.cells().is_empty());

        let val = target.get(heap.no_gc()).to_value();
        let holder = heap.alloc_managed(
            scope,
            AssocHolder::<HeapValueAssoc> {
                item: crate::HeapValue::new(val),
                opt: Some(crate::HeapValue::new(val)),
            },
        );
        (
            heap.make_global(holder.get(heap.no_gc())),
            target.cell_ptr(),
        )
    });

    heap.collect_with_verify(&[]);
    let holder = g_assoc.get(heap.no_gc()).as_ref().value();
    let relocated = cell_ptr_from_raw_value(holder.item.raw()).expect("relocated assoc item");
    assert_ne!(relocated, old_target);
    assert_eq!(
        cell_ptr_from_raw_value(holder.opt.as_ref().expect("opt").raw()),
        Some(relocated)
    );
    assert!(heap.verify_auto().is_ok());
}

#[derive(boa_heap::Trace)]
struct DirtyImmixOwner {
    child: core::cell::Cell<crate::HeapValue>,
}

#[derive(boa_heap::Trace)]
struct DirtyLargeOwner {
    child: core::cell::Cell<crate::HeapValue>,
    #[boa_heap(ignore)]
    _pad: [u8; 10 * 1024],
}

fn write_child_cell(cell: &core::cell::Cell<crate::HeapValue>, target: CellPtr, heap: &Heap) {
    let val =
        crate::Value::from_raw_in_window(target.to_raw_value().expect("target"), heap.no_gc());
    cell.set(crate::HeapValue::new(val));
}

fn read_dirty_child<T: crate::Trace + 'static>(
    heap: &Heap,
    owner: CellPtr,
    field: fn(&T) -> &core::cell::Cell<crate::HeapValue>,
) -> CellPtr {
    let payload = heap
        .cell_ref(owner)
        .expect("owner live")
        .downcast_ref::<ManagedCell<T>>(managed_shape::<T>())
        .expect("owner type")
        .value();
    cell_ptr_from_raw_value(read_cell_heap_value(field(payload))).expect("child ptr")
}

fn setup_promoted_owners(
    heap: &mut Heap,
) -> (
    core::cell::Cell<RawValue>,
    core::cell::Cell<RawValue>,
    CellPtr,
) {
    use core::cell::Cell;
    let immix = heap.alloc_managed_raw(DirtyImmixOwner {
        child: Cell::new(crate::HeapValue::undefined()),
    });
    let large = heap.alloc_managed_raw(DirtyLargeOwner {
        child: Cell::new(crate::HeapValue::undefined()),
        _pad: [0u8; 10 * 1024],
    });
    let perm = heap.alloc_perm(
        managed_shape::<DirtyImmixOwner>(),
        ManagedCell::new(DirtyImmixOwner {
            child: Cell::new(crate::HeapValue::undefined()),
        }),
    );
    let root_immix = Cell::new(immix.to_raw_value().expect("immix raw"));
    let root_large = Cell::new(large.to_raw_value().expect("large raw"));
    let mut promote_rv = Visitor::new();
    promote_rv.visit_raw_value_slot(raw_value_slot_ref(&root_immix));
    promote_rv.visit_raw_value_slot(raw_value_slot_ref(&root_large));
    heap.collect_with_roots_visitor(&promote_rv);
    (root_immix, root_large, perm)
}

#[test]
fn mark_dirty_cell_covers_immix_large_perm_and_minor_relocates_root_visitor() {
    use core::cell::Cell;

    let mut heap = Heap::new();
    heap.set_verify_on_gc(true);
    heap.set_move_all(true);

    let (root_immix, root_large, perm_owner) = setup_promoted_owners(&mut heap);
    let old_immix = cell_ptr_from_raw_value(root_immix.get()).expect("old immix");
    let old_large = cell_ptr_from_raw_value(root_large.get()).expect("old large");
    assert!(heap.is_old(old_immix) && heap.is_old(old_large) && heap.is_old(perm_owner));

    let [y_immix, y_large, y_perm, y_root] =
        [11u64, 22, 33, 44].map(|id| heap.alloc_managed_raw(SmallManaged { id }));
    let y_root_slot = Cell::new(y_root.to_raw_value().expect("y_root raw"));

    let immix_ref = heap
        .cell_ref(old_immix)
        .expect("old immix")
        .downcast_ref::<ManagedCell<DirtyImmixOwner>>(managed_shape::<DirtyImmixOwner>())
        .expect("DirtyImmixOwner");
    write_child_cell(&immix_ref.value().child, y_immix, &heap);
    let large_ref = heap
        .cell_ref(old_large)
        .expect("old large")
        .downcast_ref::<ManagedCell<DirtyLargeOwner>>(managed_shape::<DirtyLargeOwner>())
        .expect("DirtyLargeOwner");
    write_child_cell(&large_ref.value().child, y_large, &heap);
    let perm_ref = heap
        .cell_ref(perm_owner)
        .expect("perm")
        .downcast_ref::<ManagedCell<DirtyImmixOwner>>(managed_shape::<DirtyImmixOwner>())
        .expect("perm DirtyImmixOwner");
    write_child_cell(&perm_ref.value().child, y_perm, &heap);

    let mut rv = Visitor::new();
    rv.visit_raw_value_slot(raw_value_slot_ref(&root_immix));
    rv.visit_raw_value_slot(raw_value_slot_ref(&root_large));
    rv.visit_raw_value_slot(raw_value_slot_ref(&y_root_slot));

    let errs = heap
        .verify_with_visitor(&rv)
        .expect_err("missing write barriers must be detected");
    for (owner, target) in [
        (old_immix, y_immix),
        (old_large, y_large),
        (perm_owner, y_perm),
    ] {
        assert!(errs.contains(&VerifyError::MissingWriteBarrier { owner, target }));
    }

    for cell in [old_immix, old_large, perm_owner, y_root] {
        mark_dirty_cell(cell);
    }
    assert!(heap.verify_with_visitor(&rv).is_ok());
    assert_eq!(heap.remembered_len(), 3);

    assert_eq!(
        heap.collect_recommended_with_roots_visitor(&rv),
        GcKind::Minor
    );
    assert_eq!(heap.stats().minor_collections, 1);

    let new_y_root = cell_ptr_from_raw_value(y_root_slot.get()).expect("relocated y_root");
    let new_y_immix = read_dirty_child::<DirtyImmixOwner>(&heap, old_immix, |o| &o.child);
    let new_y_large = read_dirty_child::<DirtyLargeOwner>(&heap, old_large, |o| &o.child);
    let new_y_perm = read_dirty_child::<DirtyImmixOwner>(&heap, perm_owner, |o| &o.child);
    for (new_p, old_p, id) in [
        (new_y_root, y_root, 44),
        (new_y_immix, y_immix, 11),
        (new_y_large, y_large, 22),
        (new_y_perm, y_perm, 33),
    ] {
        assert_ne!(new_p, old_p);
        assert_eq!(read_small_managed_id(&heap, new_p), id);
    }
}

#[test]
fn global_slab_o1_reuses_slots_across_chunks_and_survives_out_of_order_drop() {
    let mut heap = Heap::new();
    let target = heap.alloc_managed_raw(SmallManaged { id: 7 });
    let mut slots = Vec::new();
    for _ in 0..600 {
        slots.push(raw_global_from_cell(target));
    }
    let peak_slots = heap.raw_global_slot_count();
    assert_eq!(peak_slots, 600);

    for s in slots.drain(..) {
        assert_eq!(drop_raw_global(s), 0);
    }
    assert_eq!(heap.live_raw_globals(), 0);

    // Re-allocating 600 slots reuses every freed slot in O(1) without growing slab capacity.
    for _ in 0..600 {
        slots.push(raw_global_from_cell(target));
    }
    assert_eq!(heap.raw_global_slot_count(), peak_slots);
    let leaked = slots.pop().expect("leaked handle");
    for s in slots {
        assert_eq!(drop_raw_global(s), 0);
    }
    // Dropping the heap before the final handle must not UAF when the leaked handle drops later.
    drop(heap);
    assert_eq!(drop_raw_global(leaked), 0);
}
