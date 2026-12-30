//! Unit tests and 3,000-step full-moving randomized graph oracle for J2b-2 moving GC and pinning.

#![forbid(unsafe_code)]
#![allow(clippy::large_stack_arrays)]

use core::cell::{Cell, RefCell};
use core::mem::size_of;
use std::collections::{HashMap, HashSet, VecDeque};
use std::rc::Rc;

use crate::{
    CellHeader, CellKind, CellPtr, CellRef, CellShape, CellSpace, FinalizationToken, GcKind,
    Global, GlobalValue, Heap, HeapConfig, HeapValue, HeapWeakMap, LARGE_THRESHOLD, Local,
    LocalValue, ManagedCell, Member, PinGuard, RawGlobalSlot, RawValue, SizeRule, Value, Visitor,
    WeakMember, clone_raw_global, drop_raw_global, raw_global_value, raw_value_slot_ref,
    trace_cell, untyped_cell_type_id,
};

// ---------------------------------------------------------------------------
// Test cell fixtures (zero unsafe, fully relocatable slots)
// ---------------------------------------------------------------------------

struct DropCounter {
    count: Rc<Cell<usize>>,
    log: Option<(Rc<RefCell<Vec<u64>>>, u64)>,
}

impl Drop for DropCounter {
    fn drop(&mut self) {
        self.count.set(self.count.get() + 1);
        if let Some((log, id)) = &self.log {
            log.borrow_mut().push(*id);
        }
    }
}

#[derive(boa_heap::Trace)]
struct MovableNode {
    id: u64,
    next: Member<ManagedCell<MovableNode>>,
    alt: Member<ManagedCell<MovableNode>>,
    val: HeapValue,
    weak: WeakMember<ManagedCell<MovableNode>>,
    #[boa_heap(ignore)]
    bytes: Vec<u8>,
    #[boa_heap(ignore)]
    _drop: DropCounter,
}

impl MovableNode {
    fn new(id: u64, drops: &Rc<Cell<usize>>, log: Option<&Rc<RefCell<Vec<u64>>>>) -> Self {
        let byte = u8::try_from(id % 251).expect("fits in u8");
        Self {
            id,
            next: Member::null(),
            alt: Member::null(),
            val: HeapValue::undefined(),
            weak: WeakMember::empty(),
            bytes: vec![byte; 24],
            _drop: DropCounter {
                count: Rc::clone(drops),
                log: log.map(|l| (Rc::clone(l), id)),
            },
        }
    }
}

#[derive(boa_heap::Trace)]
struct PaddedNode {
    id: u64,
    #[boa_heap(ignore)]
    fill: [u8; 300],
    #[boa_heap(ignore)]
    _drop: DropCounter,
}

impl PaddedNode {
    fn new(id: u64, drops: &Rc<Cell<usize>>) -> Self {
        let byte = u8::try_from(id % 251).expect("fits in u8");
        Self {
            id,
            fill: [byte; 300],
            _drop: DropCounter {
                count: Rc::clone(drops),
                log: None,
            },
        }
    }
}

#[derive(boa_heap::Trace)]
struct LargeRelocNode {
    id: u64,
    child: Member<ManagedCell<MovableNode>>,
    #[boa_heap(ignore)]
    blob: [u8; LARGE_THRESHOLD + 64],
    #[boa_heap(ignore)]
    _drop: DropCounter,
}

impl LargeRelocNode {
    fn new(id: u64, drops: &Rc<Cell<usize>>, log: Option<&Rc<RefCell<Vec<u64>>>>) -> Self {
        assert!(size_of::<ManagedCell<Self>>() > LARGE_THRESHOLD);
        Self {
            id,
            child: Member::null(),
            blob: [0xA5; LARGE_THRESHOLD + 64],
            _drop: DropCounter {
                count: Rc::clone(drops),
                log: log.map(|l| (Rc::clone(l), id)),
            },
        }
    }
}

#[repr(C)]
#[derive(boa_heap::Trace)]
struct PermHolder {
    header: CellHeader,
    id: u64,
    child: Member<ManagedCell<MovableNode>>,
}

impl crate::HeapCell for PermHolder {
    fn cell_header(&self) -> CellHeader {
        self.header
    }
}

static PERM_HOLDER_KIND: CellKind = CellKind {
    name: "MovingPermHolder",
    size: SizeRule::Fixed(size_of::<PermHolder>()),
    trace: |cell, visitor| trace_cell::<PermHolder>(cell, &PERM_HOLDER_SHAPE, visitor),
    finalize: None,
    type_id: untyped_cell_type_id,
};
static PERM_HOLDER_SHAPE: CellShape = CellShape {
    kind: &PERM_HOLDER_KIND,
};

#[repr(C)]
struct ReadOnlyLink {
    header: CellHeader,
    target: Cell<Option<CellPtr>>,
}

static READONLY_KIND: CellKind = CellKind {
    name: "MovingReadOnlyLink",
    size: SizeRule::Fixed(size_of::<ReadOnlyLink>()),
    trace: trace_readonly_link,
    finalize: None,
    type_id: untyped_cell_type_id,
};
static READONLY_SHAPE: CellShape = CellShape {
    kind: &READONLY_KIND,
};

fn trace_readonly_link(cell: CellRef<'_>, visitor: &mut Visitor) {
    let link = cell
        .downcast_ref::<ReadOnlyLink>(&READONLY_SHAPE)
        .expect("ReadOnlyLink");
    if let Some(target) = link.target.get() {
        visitor.visit_cell(target);
    }
}

fn raw_obj(ptr: CellPtr) -> RawValue {
    ptr.to_raw_value().expect("48-bit aligned cell pointer")
}

fn gc_at<T: crate::HeapCell>(ptr: CellPtr, no_gc: crate::NoGc<'_>) -> crate::Gc<'_, T> {
    Value::from_raw_checked(raw_obj(ptr), no_gc)
        .and_then(|v| v.as_gc::<T>(no_gc))
        .expect("live cell of expected HeapCell type")
}

// ---------------------------------------------------------------------------
// 0. Slot primitives, header forwarding check, and read-only pin safety
// ---------------------------------------------------------------------------

#[test]
fn internal_visitors_preserve_observable_edges_and_pin_sets() {
    use crate::{EphemeronValueSlot, WeakSlot, raw::ephemeron_value_slot_ref, weak_slot_ref};

    let drops = Rc::new(Cell::new(0usize));
    let mut heap = Heap::new();
    let a = heap.alloc_managed_raw(MovableNode::new(1, &drops, None));
    let b = heap.alloc_managed_raw(MovableNode::new(2, &drops, None));
    let slot = Cell::new(raw_obj(b));
    let number = Cell::new(RawValue::from_i32(42));
    let key = WeakSlot::new(Some(a));
    let value = WeakSlot::new(Some(b));
    let boxed = EphemeronValueSlot::new(raw_obj(b));
    let key = weak_slot_ref(&key);
    let value = weak_slot_ref(&value);
    let boxed = ephemeron_value_slot_ref(&boxed);

    for (mut visitor, direct, slots) in [
        (Visitor::new(), true, true),
        (Visitor::marking(), false, false),
        (Visitor::relocating(), false, true),
    ] {
        // 模拟逐对象标记和记忆集扫描。clear 不能重置访问模式。
        for all in [false, true] {
            visitor.visit_cell(a);
            visitor.visit_raw_value_slot(raw_value_slot_ref(&slot));
            visitor.visit_raw_value_slot(raw_value_slot_ref(&number));
            visitor.visit_raw_value(raw_obj(a));
            visitor.visit_weak_slot(key);
            visitor.visit_ephemeron(a, b);
            visitor.visit_ephemeron_slots(key, value);
            visitor.visit_ephemeron_value(key, boxed);
            assert_eq!(visitor.cells(), &[a, b, a]);
            assert_eq!(visitor.readonly_cells, [a, a, a, b]);
            assert_eq!(visitor.weak_slots, [key]);
            assert!(visitor.saw_weak_or_ephemeron);
            assert_eq!(visitor.ephemerons, [(a, b); 3]);
            assert_eq!(visitor.ephemeron_slots, [(key, value)]);
            assert_eq!(visitor.ephemeron_value_slots.len(), 1);
            assert_eq!(visitor.ephemeron_value_slots[0].1, boxed);
            if direct {
                assert_eq!(visitor.direct_cells, [a, a]);
            } else {
                assert_eq!(visitor.direct_cells.capacity(), 0);
            }
            if slots {
                assert_eq!(
                    visitor.value_slots,
                    [raw_value_slot_ref(&slot), raw_value_slot_ref(&number)]
                );
            } else {
                assert_eq!(visitor.value_slots.capacity(), 0);
            }
            visitor.clear(all);
            assert!(visitor.cells().is_empty());
            assert!(visitor.direct_cells.is_empty() && visitor.value_slots.is_empty());
            assert_eq!(visitor.readonly_cells.is_empty(), all);
            assert_eq!(visitor.ephemerons.is_empty(), all);
            assert_eq!(visitor.weak_slots.is_empty(), all);
            visitor.clear(true);
        }
    }
}

#[test]
fn reusable_root_visitor_reads_slots_again_and_keeps_direct_roots_pinned() {
    let drops = Rc::new(Cell::new(0usize));
    let mut heap = Heap::new();
    heap.set_move_all(true);
    heap.set_verify_on_gc(true);
    let pinned = heap.alloc_managed_raw(MovableNode::new(1, &drops, None));
    let movable = heap.alloc_managed_raw(MovableNode::new(2, &drops, None));
    let slot = Cell::new(RawValue::from_i32(7));
    let mut roots = Visitor::new();
    roots.visit_cell(pinned);
    roots.visit_raw_value_slot(raw_value_slot_ref(&slot));
    assert_eq!(roots.cells(), &[pinned]);

    // 槽在登记后才变成对象，不能用登记时的强边列表替代读取槽。
    slot.set(raw_obj(movable));
    heap.collect_minor_with_roots_visitor(&roots);
    let promoted = CellPtr::from_gc_raw_value(slot.get()).expect("promoted");
    assert_ne!(promoted, movable);
    assert!(heap.is_live(pinned) && heap.is_live(promoted));

    heap.collect_with_roots_visitor(&roots);
    let relocated = CellPtr::from_gc_raw_value(slot.get()).expect("relocated");
    assert_ne!(relocated, promoted);
    assert!(heap.is_live(pinned) && heap.is_live(relocated));
    assert_eq!(drops.get(), 0);
}

#[test]
fn raw_value_slot_ref_header_and_readonly_implicit_pin_protection() {
    let hdr = CellHeader::new(&PERM_HOLDER_SHAPE);
    assert!(!hdr.is_forwarded());
    assert_eq!(hdr.forwarding_target(), None);

    let cell_slot = Cell::new(RawValue::from_i32(7));
    let slot_ref = raw_value_slot_ref(&cell_slot);
    assert_eq!(slot_ref.get(), RawValue::from_i32(7));
    slot_ref.set(RawValue::from_i32(99));
    assert_eq!(cell_slot.get(), RawValue::from_i32(99));

    let drops = Rc::new(Cell::new(0usize));
    let mut heap = Heap::new();
    heap.set_move_all(true);
    heap.set_verify_on_gc(true);

    let child = heap.alloc_managed_raw(MovableNode::new(1, &drops, None));
    let holder = heap.alloc_fixed(
        &READONLY_SHAPE,
        ReadOnlyLink {
            header: CellHeader::new(&READONLY_SHAPE),
            target: Cell::new(Some(child)),
        },
    );

    // Even under `move_all`, cells referenced via read-only `extra_roots` or `visit_cell`
    // must remain implicitly pinned so raw pointers stay valid.
    heap.collect_minor_with_verify(&[holder]);
    assert!(heap.is_live(holder) && heap.is_live(child));
    heap.collect_with_verify(&[holder]);
    assert!(heap.is_live(holder) && heap.is_live(child));
    assert_eq!(heap.stats().moved_objects, 0);
}

// ---------------------------------------------------------------------------
// 1. `move_all` stress test across every handle family, cycles, weak & ephemerons
// ---------------------------------------------------------------------------

struct MoveAllFixture<'s> {
    local_a: Local<'s, ManagedCell<MovableNode>>,
    local_val: LocalValue<'s>,
    global_b: Global<ManagedCell<MovableNode>>,
    global_val: GlobalValue,
    raw_slot: RawGlobalSlot,
    map_global: Global<ManagedCell<HeapWeakMap>>,
    k1_global: Global<ManagedCell<MovableNode>>,
}

fn build_move_all_fixture<'s>(
    heap: &mut Heap,
    scope: &crate::Scope<'s>,
    drops: &Rc<Cell<usize>>,
) -> (MoveAllFixture<'s>, [CellPtr; 7]) {
    let a = heap.alloc_managed(scope, MovableNode::new(1, drops, None));
    let b = heap.alloc_managed(scope, MovableNode::new(2, drops, None));
    let c = heap.alloc_managed(scope, MovableNode::new(3, drops, None));
    let d = heap.alloc_managed(scope, MovableNode::new(4, drops, None));
    let raw_target = heap.alloc_managed(scope, MovableNode::new(5, drops, None));
    let dead_weak = heap.alloc_managed(scope, MovableNode::new(6, drops, None));
    let map = heap.alloc_managed(scope, HeapWeakMap::new());
    let k1 = heap.alloc_managed(scope, MovableNode::new(10, drops, None));
    let k2 = heap.alloc_managed(scope, MovableNode::new(11, drops, None));
    let leaf = heap.alloc_managed(scope, MovableNode::new(12, drops, None));
    let dead_k = heap.alloc_managed(scope, MovableNode::new(13, drops, None));
    let dead_v = heap.alloc_managed(scope, MovableNode::new(14, drops, None));

    let (local_val, global_b, global_val, raw_slot, map_global, k1_global) = {
        let no_gc = heap.no_gc();
        let (ga, gb, gc, gd) = (a.get(no_gc), b.get(no_gc), c.get(no_gc), d.get(no_gc));
        ga.as_ref().value().next.set(ga, gb, heap);
        gb.as_ref().value().next.set(gb, ga, heap);
        gb.as_ref().value().alt.set(gb, gb, heap);
        ga.as_ref().value().val.set(ga, gc.to_value(), heap);
        gc.as_ref().value().val.set(gc, Value::from_i32(777), heap);
        ga.as_ref().value().weak.set(Some(gb));
        gb.as_ref().value().weak.set(Some(dead_weak.get(no_gc)));

        let wm = map.get(no_gc).as_ref().value();
        let _ = wm.insert(k2.cell_ptr(), leaf.get(no_gc).to_raw_value());
        let _ = wm.insert(k1.cell_ptr(), k2.get(no_gc).to_raw_value());
        let _ = wm.insert(dead_k.cell_ptr(), dead_v.get(no_gc).to_raw_value());

        let lv = scope.root_value(gd.to_value());
        let gb_root = heap.make_global(gb);
        let gv = heap.make_global_value(gc.to_value());
        let rs = heap.alloc_raw_global(raw_target.get(no_gc).to_raw_value());
        let mg = heap.make_global(map.get(no_gc));
        let k1g = heap.make_global(k1.get(no_gc));
        (lv, gb_root, gv, rs, mg, k1g)
    };
    heap.register_finalization(a.cell_ptr(), FinalizationToken(101));
    heap.register_finalization(dead_weak.cell_ptr(), FinalizationToken(102));

    let initial_ptrs = [
        a.cell_ptr(),
        b.cell_ptr(),
        c.cell_ptr(),
        d.cell_ptr(),
        raw_target.cell_ptr(),
        map.cell_ptr(),
        k1.cell_ptr(),
    ];
    let fixture = MoveAllFixture {
        local_a: a,
        local_val,
        global_b,
        global_val,
        raw_slot,
        map_global,
        k1_global,
    };
    (fixture, initial_ptrs)
}

fn assert_move_all_contents(heap: &Heap, f: &MoveAllFixture<'_>) {
    let no_gc = heap.no_gc();
    let (ga, gb) = (f.local_a.get(no_gc), f.global_b.get(no_gc));
    assert_eq!((ga.as_ref().value().id, gb.as_ref().value().id), (1, 2));
    assert_eq!(ga.as_ref().value().next.get(no_gc), Some(gb));
    assert_eq!(gb.as_ref().value().next.get(no_gc), Some(ga));
    assert_eq!(gb.as_ref().value().alt.get(no_gc), Some(gb));
    assert_eq!(ga.as_ref().value().weak.get(no_gc), Some(gb));
    assert!(gb.as_ref().value().weak.is_empty());

    let gc = f
        .global_val
        .get(no_gc)
        .as_gc::<ManagedCell<MovableNode>>(no_gc)
        .expect("GlobalValue live");
    assert_eq!(gc.as_ref().value().id, 3);
    assert_eq!(gc.as_ref().value().val.get(no_gc).as_i32(), Some(777));
    assert_eq!(
        ga.as_ref()
            .value()
            .val
            .get(no_gc)
            .as_gc::<ManagedCell<MovableNode>>(no_gc),
        Some(gc)
    );
    let gd = f
        .local_val
        .get(no_gc)
        .as_gc::<ManagedCell<MovableNode>>(no_gc)
        .expect("LocalValue live");
    assert_eq!(gd.as_ref().value().id, 4);

    let raw_node = Value::from_raw_global(f.raw_slot, no_gc)
        .and_then(|v| v.as_gc::<ManagedCell<MovableNode>>(no_gc))
        .expect("RawGlobalSlot live");
    assert_eq!(raw_node.as_ref().value().id, 5);
    assert_eq!(raw_node.as_ref().value().bytes, vec![5u8; 24]);

    let wm = f.map_global.get(no_gc).as_ref().value();
    assert_eq!(wm.len(), 2);
    let k2_raw = wm.get(f.k1_global.cell_ptr()).expect("k1 relocated");
    let k2 = Value::from_raw_checked(k2_raw, no_gc)
        .and_then(|v| v.as_gc::<ManagedCell<MovableNode>>(no_gc))
        .expect("k2 live");
    assert_eq!(k2.as_ref().value().id, 11);
    let leaf_raw = wm.get(k2.cell_ptr()).expect("k2 relocated");
    let leaf = Value::from_raw_checked(leaf_raw, no_gc)
        .and_then(|v| v.as_gc::<ManagedCell<MovableNode>>(no_gc))
        .expect("leaf live");
    assert_eq!(leaf.as_ref().value().id, 12);
}

#[test]
fn move_all_relocates_all_handle_families_and_preserves_drop_counts() {
    let drops = Rc::new(Cell::new(0usize));
    {
        let mut heap = Heap::new();
        heap.set_move_all(true);
        heap.set_verify_on_gc(true);
        assert!(heap.move_all());

        let (raw_slot, global_b) = heap.scope(|heap, scope| {
            let (f, init_ptrs) = heap.scope(|heap, inner| {
                let (f, ptrs) = build_move_all_fixture(heap, inner, &drops);
                let escaped_a = inner.escape(scope, f.local_a);
                let escaped_lv = inner.escape_value(scope, f.local_val);
                (
                    MoveAllFixture {
                        local_a: escaped_a,
                        local_val: escaped_lv,
                        global_b: f.global_b,
                        global_val: f.global_val,
                        raw_slot: f.raw_slot,
                        map_global: f.map_global,
                        k1_global: f.k1_global,
                    },
                    ptrs,
                )
            });

            heap.collect_minor_with_verify(&[]);
            assert!(heap.stats().moved_objects >= 9 && heap.stats().moved_bytes > 0);
            assert_eq!(drops.get(), 3);
            assert_eq!(heap.take_pending_cleanups(), vec![FinalizationToken(102)]);

            let after_minor = [
                f.local_a.cell_ptr(),
                f.global_b.cell_ptr(),
                f.global_val.get(heap.no_gc()).as_cell_ptr().expect("obj"),
                f.local_val.get(heap.no_gc()).as_cell_ptr().expect("obj"),
                CellPtr::from_object_raw_value(raw_global_value(f.raw_slot)).expect("obj"),
                f.map_global.cell_ptr(),
                f.k1_global.cell_ptr(),
            ];
            for (before, after) in init_ptrs.iter().zip(after_minor.iter()) {
                assert_ne!(before, after, "move_all minor GC must relocate cell");
            }
            assert_move_all_contents(heap, &f);

            let mut prev_a = f.local_a.cell_ptr();
            for _ in 0..3 {
                heap.collect_with_verify(&[]);
                let cur_a = f.local_a.cell_ptr();
                assert_ne!(cur_a, prev_a, "move_all full GC must relocate cell");
                prev_a = cur_a;
                assert_move_all_contents(heap, &f);
            }
            assert_eq!(drops.get(), 3);

            let cloned = clone_raw_global(f.raw_slot);
            assert_eq!(drop_raw_global(cloned), 1);
            (f.raw_slot, f.global_b)
        });

        heap.collect_with_verify(&[]);
        assert!(heap.take_pending_cleanups().is_empty());

        assert_eq!(drop_raw_global(raw_slot), 0);
        drop(global_b);
        heap.collect_with_verify(&[]);
        assert_eq!(heap.take_pending_cleanups(), vec![FinalizationToken(101)]);
        assert_eq!(heap.stats().live_bytes, 0);
        assert_eq!(drops.get(), 11);
    }
    assert_eq!(drops.get(), 11);
}

// ---------------------------------------------------------------------------
// 2. `PinGuard` single & nested/re-entrant pinning across minor/full `move_all`
// ---------------------------------------------------------------------------

#[test]
fn pin_guard_and_nested_reentrant_pinning_prevent_relocation() {
    let drops = Rc::new(Cell::new(0usize));
    let mut heap = Heap::new();
    heap.set_move_all(true);
    heap.set_verify_on_gc(true);

    heap.scope(|heap, scope| {
        let pinned = heap.alloc_managed(scope, MovableNode::new(100, &drops, None));
        let movable = heap.alloc_managed(scope, MovableNode::new(200, &drops, None));
        {
            let no_gc = heap.no_gc();
            let (gp, gm) = (pinned.get(no_gc), movable.get(no_gc));
            gp.as_ref().value().next.set(gp, gm, heap);
            gm.as_ref().value().next.set(gm, gp, heap);
        }

        let pinned_addr = pinned.cell_ptr();
        let initial_movable_addr = movable.cell_ptr();
        assert!(!heap.is_pinned(pinned_addr));

        let g1 = heap.pin(pinned);
        let g2 = heap.pin_cell(pinned_addr);
        assert_eq!(
            (g1.cell_ptr(), g2.addr()),
            (pinned_addr, pinned_addr.addr())
        );
        assert!(heap.is_pinned(pinned_addr));

        heap.collect_minor_with_verify(&[]);
        assert_eq!(pinned.cell_ptr(), pinned_addr);
        assert_ne!(movable.cell_ptr(), initial_movable_addr);
        let movable_after_minor = movable.cell_ptr();

        heap.collect_with_verify(&[]);
        assert_eq!(pinned.cell_ptr(), pinned_addr);
        assert_ne!(movable.cell_ptr(), movable_after_minor);

        drop(g1);
        assert!(heap.is_pinned(pinned_addr));
        heap.collect_with_verify(&[]);
        assert_eq!(pinned.cell_ptr(), pinned_addr);
        {
            let no_gc = heap.no_gc();
            let (gp, gm) = (pinned.get(no_gc), movable.get(no_gc));
            assert_eq!(gp.as_ref().value().id, 100);
            assert_eq!(gp.as_ref().value().next.get(no_gc), Some(gm));
            assert_eq!(gm.as_ref().value().next.get(no_gc), Some(gp));
        }

        drop(g2);
        assert!(!heap.is_pinned(pinned_addr));
        heap.collect_with_verify(&[]);
        assert_ne!(pinned.cell_ptr(), pinned_addr);
        assert_eq!(pinned.get(heap.no_gc()).as_ref().value().id, 100);

        let unrooted = heap.alloc_managed_raw(MovableNode::new(300, &drops, None));
        let dead_guard = heap.pin_cell(unrooted);
        assert!(heap.is_pinned(unrooted));
        heap.collect_with_verify(&[]);
        assert!(!heap.is_live(unrooted) && !heap.is_pinned(unrooted));
        drop(dead_guard);
    });

    heap.collect_with_verify(&[]);
    assert_eq!(drops.get(), 3);
    assert_eq!(heap.stats().live_bytes, 0);
}

// ---------------------------------------------------------------------------
// 3. Full GC defragmentation compacts sparse blocks and returns empty blocks
// ---------------------------------------------------------------------------

#[test]
fn full_gc_defragmentation_compacts_fragmented_blocks() {
    let drops = Rc::new(Cell::new(0usize));
    let mut heap = Heap::with_config(HeapConfig {
        gc_threshold_bytes: 1024 * 1024,
        max_pooled_blocks: 0,
        growth_factor_percent: 200,
    });
    assert!(!heap.move_all());
    heap.set_verify_on_gc(true);

    let mut survivors = Vec::new();
    let groups = 240u64;
    heap.scope(|heap, scope| {
        for i in 0..groups {
            let live = heap.alloc_managed(scope, PaddedNode::new(i, &drops));
            survivors.push(heap.make_global(live.get(heap.no_gc())));
            for j in 0..3u64 {
                let _short_lived =
                    heap.alloc_managed_raw(PaddedNode::new(10_000 + i * 3 + j, &drops));
            }
        }
    });

    let blocks_before = heap.stats().immix_blocks;
    assert!(blocks_before >= 8);
    assert_eq!(heap.stats().moved_objects, 0);

    heap.collect_with_verify(&[]);
    let stats = heap.stats();
    assert!(stats.moved_objects > 0 && stats.moved_bytes > 0);
    assert!(
        stats.immix_blocks < blocks_before,
        "expected compaction: before={blocks_before}, after={}",
        stats.immix_blocks
    );
    assert_eq!(drops.get(), usize::try_from(groups * 3).expect("fits"));

    {
        let no_gc = heap.no_gc();
        for (idx, g) in survivors.iter().enumerate() {
            let node = g.get(no_gc).as_ref().value();
            assert_eq!(node.id, idx as u64);
            let expected_byte = u8::try_from(idx % 251).expect("u8");
            assert!(node.fill.iter().all(|&b| b == expected_byte));
        }
    }

    drop(survivors);
    heap.collect_with_verify(&[]);
    assert_eq!(heap.stats().immix_blocks, 0);
    assert_eq!(drops.get(), usize::try_from(groups * 4).expect("fits"));
}

// ---------------------------------------------------------------------------
// 4. Minor GC survivor evacuation + old->young write-barrier edge relocation
// ---------------------------------------------------------------------------

struct MinorOldOwners {
    old_immix: Global<ManagedCell<MovableNode>>,
    old_large: Global<ManagedCell<LargeRelocNode>>,
    old_map: Global<ManagedCell<HeapWeakMap>>,
    perm_owner: CellPtr,
}

fn wire_minor_evac_young(
    heap: &mut Heap,
    owners: &MinorOldOwners,
    drops: &Rc<Cell<usize>>,
) -> ([CellPtr; 7], Global<ManagedCell<MovableNode>>) {
    heap.scope(|heap, scope| {
        let y_member = heap.alloc_managed(scope, MovableNode::new(10, drops, None));
        let y_child = heap.alloc_managed(scope, MovableNode::new(11, drops, None));
        let y_hv = heap.alloc_managed(scope, MovableNode::new(12, drops, None));
        let y_from_large = heap.alloc_managed(scope, MovableNode::new(13, drops, None));
        let y_from_perm = heap.alloc_managed(scope, MovableNode::new(14, drops, None));
        let y_key = heap.alloc_managed(scope, MovableNode::new(15, drops, None));
        let y_val = heap.alloc_managed(scope, MovableNode::new(16, drops, None));
        for i in 0..32u64 {
            let _ = heap.alloc_managed_raw(MovableNode::new(1000 + i, drops, None));
        }

        let g_key = {
            let no_gc = heap.no_gc();
            let (oi, ol, ym) = (
                owners.old_immix.get(no_gc),
                owners.old_large.get(no_gc),
                y_member.get(no_gc),
            );
            ym.as_ref().value().next.set(ym, y_child.get(no_gc), heap);
            oi.as_ref().value().next.set(oi, ym, heap);
            oi.as_ref()
                .value()
                .val
                .set(oi, y_hv.get(no_gc).to_value(), heap);
            oi.as_ref().value().weak.set(Some(y_child.get(no_gc)));
            ol.as_ref()
                .value()
                .child
                .set(ol, y_from_large.get(no_gc), heap);
            let perm_gc = Value::from_raw_checked(raw_obj(owners.perm_owner), no_gc)
                .and_then(|v| v.as_gc::<PermHolder>(no_gc))
                .expect("PermHolder");
            perm_gc
                .as_ref()
                .child
                .set(perm_gc, y_from_perm.get(no_gc), heap);
            let wm = owners.old_map.get(no_gc).as_ref().value();
            let _ = wm.insert(y_key.cell_ptr(), y_val.get(no_gc).to_raw_value());
            heap.make_global(y_key.get(no_gc))
        };
        (
            [
                y_member.cell_ptr(),
                y_child.cell_ptr(),
                y_hv.cell_ptr(),
                y_from_large.cell_ptr(),
                y_from_perm.cell_ptr(),
                y_key.cell_ptr(),
                y_val.cell_ptr(),
            ],
            g_key,
        )
    })
}

fn assert_minor_evac_edges(
    heap: &Heap,
    owners: &MinorOldOwners,
    y_ptrs: &[CellPtr; 7],
    g_y_key: &Global<ManagedCell<MovableNode>>,
) {
    let no_gc = heap.no_gc();
    let oi = owners.old_immix.get(no_gc).as_ref().value();
    let ym = oi.next.get(no_gc).expect("y_member relocated");
    assert_ne!(ym.cell_ptr(), y_ptrs[0]);
    assert!(heap.is_old(ym.cell_ptr()) && ym.as_ref().value().id == 10);

    let yc = ym.as_ref().value().next.get(no_gc).expect("y_child");
    assert_ne!(yc.cell_ptr(), y_ptrs[1]);
    assert_eq!(yc.as_ref().value().id, 11);
    assert_eq!(oi.weak.get(no_gc), Some(yc));

    let yhv = oi
        .val
        .get(no_gc)
        .as_gc::<ManagedCell<MovableNode>>(no_gc)
        .expect("y_hv");
    assert_ne!(yhv.cell_ptr(), y_ptrs[2]);
    assert_eq!(yhv.as_ref().value().id, 12);

    let ol = owners.old_large.get(no_gc).as_ref().value();
    assert!(ol.blob.iter().all(|&b| b == 0xA5));
    let yfl = ol.child.get(no_gc).expect("y_from_large");
    assert_ne!(yfl.cell_ptr(), y_ptrs[3]);
    assert_eq!(yfl.as_ref().value().id, 13);

    let yfp = heap
        .cell_ref(owners.perm_owner)
        .expect("perm live")
        .downcast_ref::<PermHolder>(&PERM_HOLDER_SHAPE)
        .expect("PermHolder")
        .child
        .get(no_gc)
        .expect("y_from_perm");
    assert_ne!(yfp.cell_ptr(), y_ptrs[4]);
    assert_eq!(yfp.as_ref().value().id, 14);

    assert_ne!(g_y_key.cell_ptr(), y_ptrs[5]);
    let wm = owners.old_map.get(no_gc).as_ref().value();
    let yv_raw = wm.get(g_y_key.cell_ptr()).expect("y_key relocated");
    let yv = Value::from_raw_checked(yv_raw, no_gc)
        .and_then(|v| v.as_gc::<ManagedCell<MovableNode>>(no_gc))
        .expect("y_val");
    assert_ne!(yv.cell_ptr(), y_ptrs[6]);
    assert_eq!(yv.as_ref().value().id, 16);
}

#[test]
fn minor_gc_evacuates_survivors_and_relocates_old_to_young_edges() {
    let drops = Rc::new(Cell::new(0usize));
    let mut heap = Heap::with_config(HeapConfig {
        gc_threshold_bytes: 1024 * 1024,
        max_pooled_blocks: 0,
        growth_factor_percent: 200,
    });
    heap.set_verify_on_gc(true);
    heap.set_evacuate_young(true);
    assert!(heap.evacuate_young());

    let owners = heap.scope(|heap, scope| {
        let oi = heap.alloc_managed(scope, MovableNode::new(1, &drops, None));
        let ol = heap.alloc_managed(scope, LargeRelocNode::new(2, &drops, None));
        let om = heap.alloc_managed(scope, HeapWeakMap::new());
        let perm_owner = heap.alloc_perm(
            &PERM_HOLDER_SHAPE,
            PermHolder {
                header: CellHeader::new(&PERM_HOLDER_SHAPE),
                id: 3,
                child: Member::null(),
            },
        );
        let no_gc = heap.no_gc();
        MinorOldOwners {
            old_immix: heap.make_global(oi.get(no_gc)),
            old_large: heap.make_global(ol.get(no_gc)),
            old_map: heap.make_global(om.get(no_gc)),
            perm_owner,
        }
    });
    heap.collect_minor_with_verify(&[]);
    let old_large_addr = owners.old_large.cell_ptr();
    assert!(heap.is_old(owners.old_immix.cell_ptr()) && heap.is_old(old_large_addr));

    let (y_ptrs, g_y_key) = wire_minor_evac_young(&mut heap, &owners, &drops);
    let moved_before = heap.stats().moved_objects;
    heap.collect_minor_with_verify(&[]);
    assert!(heap.stats().moved_objects >= moved_before + 7);
    assert_eq!(owners.old_large.cell_ptr(), old_large_addr);
    assert_eq!(drops.get(), 32);
    assert_minor_evac_edges(&heap, &owners, &y_ptrs, &g_y_key);

    // Default-mode natural minor evacuation on a sparse pure-young block.
    let mut fresh_heap = Heap::with_config(HeapConfig {
        gc_threshold_bytes: 1024 * 1024,
        max_pooled_blocks: 0,
        growth_factor_percent: 200,
    });
    fresh_heap.set_verify_on_gc(true);
    let kept_sparse = fresh_heap.scope(|heap, scope| {
        let mut kept = Vec::new();
        for i in 0..48u64 {
            let n = heap.alloc_managed(scope, PaddedNode::new(500 + i, &drops));
            if i % 8 == 0 {
                kept.push((heap.make_global(n.get(heap.no_gc())), n.cell_ptr()));
            }
        }
        kept
    });
    fresh_heap.collect_minor_with_verify(&[]);
    assert!(fresh_heap.stats().moved_objects >= 6);
    for (g, old_ptr) in &kept_sparse {
        assert_ne!(g.cell_ptr(), *old_ptr);
        assert!(fresh_heap.is_old(g.cell_ptr()));
    }
}

// ---------------------------------------------------------------------------
// 5. 3,000-step full-moving randomized mixed minor/full/pin/weak/ephemeron oracle
// ---------------------------------------------------------------------------

struct Rng(u64);

impl Rng {
    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }

    fn range(&mut self, upper: usize) -> usize {
        if upper == 0 {
            return 0;
        }
        usize::try_from(self.next_u64() % u64::try_from(upper).expect("u64")).expect("usize")
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum OracleKind {
    Movable,
    WeakMap,
    Large,
    Perm,
}

#[derive(Clone, Copy)]
enum RootHandle {
    GlobalNode(usize),
    GlobalMap(usize),
    GlobalLarge(usize),
    RawNode(usize),
}

struct OracleNode {
    kind: OracleKind,
    ptr: CellPtr,
    strong: Vec<Option<usize>>,
    weak: Option<usize>,
    weak_map: HashMap<usize, usize>,
    alive: bool,
    old: bool,
    pins: Vec<PinGuard>,
}

struct MovingOracle {
    heap: Heap,
    nodes: Vec<OracleNode>,
    live_ids: Vec<usize>,
    g_nodes: Vec<Option<Global<ManagedCell<MovableNode>>>>,
    g_maps: Vec<Option<Global<ManagedCell<HeapWeakMap>>>>,
    g_larges: Vec<Option<Global<ManagedCell<LargeRelocNode>>>>,
    raw_slots: Vec<Option<RawGlobalSlot>>,
    roots: Vec<(usize, RootHandle)>,
    fin_regs: Vec<(usize, u64)>,
    next_token: u64,
    finalized_ids: Rc<RefCell<Vec<u64>>>,
    finalized_count: Rc<Cell<usize>>,
    rng: Rng,
}

impl MovingOracle {
    fn new(seed: u64) -> Self {
        let mut heap = Heap::with_config(HeapConfig {
            gc_threshold_bytes: 16 * 1024,
            max_pooled_blocks: 4,
            growth_factor_percent: 200,
        });
        heap.set_move_all(true);
        heap.set_verify_on_gc(true);
        Self {
            heap,
            nodes: Vec::new(),
            live_ids: Vec::new(),
            g_nodes: Vec::new(),
            g_maps: Vec::new(),
            g_larges: Vec::new(),
            raw_slots: Vec::new(),
            roots: Vec::new(),
            fin_regs: Vec::new(),
            next_token: 1,
            finalized_ids: Rc::new(RefCell::new(Vec::new())),
            finalized_count: Rc::new(Cell::new(0)),
            rng: Rng(seed),
        }
    }

    fn pick_live(&mut self) -> Option<usize> {
        (!self.live_ids.is_empty()).then(|| self.live_ids[self.rng.range(self.live_ids.len())])
    }

    fn pick_live_movable(&mut self) -> Option<usize> {
        let candidates: Vec<usize> = self
            .live_ids
            .iter()
            .copied()
            .filter(|&id| self.nodes[id].kind == OracleKind::Movable)
            .collect();
        (!candidates.is_empty()).then(|| candidates[self.rng.range(candidates.len())])
    }

    fn spawn(&mut self) {
        let id = self.nodes.len();
        let roll = self.rng.range(100);
        let (kind, ptr, slots, old) = if roll < 74 {
            let p = self.heap.alloc_managed_raw(MovableNode::new(
                id as u64,
                &self.finalized_count,
                Some(&self.finalized_ids),
            ));
            (OracleKind::Movable, p, 3, false)
        } else if roll < 90 {
            let p = self.heap.alloc_managed_raw(HeapWeakMap::new());
            (OracleKind::WeakMap, p, 0, false)
        } else if roll < 96 {
            let p = self.heap.alloc_managed_raw(LargeRelocNode::new(
                id as u64,
                &self.finalized_count,
                Some(&self.finalized_ids),
            ));
            (OracleKind::Large, p, 1, false)
        } else {
            let p = self.heap.alloc_perm(
                &PERM_HOLDER_SHAPE,
                PermHolder {
                    header: CellHeader::new(&PERM_HOLDER_SHAPE),
                    id: id as u64,
                    child: Member::null(),
                },
            );
            (OracleKind::Perm, p, 1, true)
        };

        self.nodes.push(OracleNode {
            kind,
            ptr,
            strong: vec![None; slots],
            weak: None,
            weak_map: HashMap::new(),
            alive: true,
            old,
            pins: Vec::new(),
        });
        self.live_ids.push(id);
        if kind != OracleKind::Perm && self.rng.range(4) == 0 && self.roots.len() < 28 {
            self.add_root(id);
        }
        if !old && self.rng.range(8) == 0 {
            let tok = self.next_token;
            self.next_token += 1;
            self.heap.register_finalization(ptr, FinalizationToken(tok));
            self.fin_regs.push((id, tok));
        }
    }

    fn add_root(&mut self, id: usize) {
        let ptr = self.nodes[id].ptr;
        let handle = match self.nodes[id].kind {
            OracleKind::Movable => {
                if self.rng.range(3) == 0 {
                    let idx = self.raw_slots.len();
                    self.raw_slots
                        .push(Some(self.heap.alloc_raw_global(raw_obj(ptr))));
                    RootHandle::RawNode(idx)
                } else {
                    let g = self
                        .heap
                        .make_global(gc_at::<ManagedCell<MovableNode>>(ptr, self.heap.no_gc()));
                    let idx = self.g_nodes.len();
                    self.g_nodes.push(Some(g));
                    RootHandle::GlobalNode(idx)
                }
            }
            OracleKind::WeakMap => {
                let g = self
                    .heap
                    .make_global(gc_at::<ManagedCell<HeapWeakMap>>(ptr, self.heap.no_gc()));
                let idx = self.g_maps.len();
                self.g_maps.push(Some(g));
                RootHandle::GlobalMap(idx)
            }
            OracleKind::Large => {
                let g = self
                    .heap
                    .make_global(gc_at::<ManagedCell<LargeRelocNode>>(ptr, self.heap.no_gc()));
                let idx = self.g_larges.len();
                self.g_larges.push(Some(g));
                RootHandle::GlobalLarge(idx)
            }
            OracleKind::Perm => return,
        };
        self.roots.push((id, handle));
    }

    fn release_handle(&mut self, handle: RootHandle) {
        match handle {
            RootHandle::GlobalNode(i) => self.g_nodes[i] = None,
            RootHandle::GlobalMap(i) => self.g_maps[i] = None,
            RootHandle::GlobalLarge(i) => self.g_larges[i] = None,
            RootHandle::RawNode(i) => {
                if let Some(slot) = self.raw_slots[i].take() {
                    let _ = drop_raw_global(slot);
                }
            }
        }
    }

    fn handle_cell_ptr(&self, handle: RootHandle) -> CellPtr {
        match handle {
            RootHandle::GlobalNode(i) => self.g_nodes[i].as_ref().expect("g_node").cell_ptr(),
            RootHandle::GlobalMap(i) => self.g_maps[i].as_ref().expect("g_map").cell_ptr(),
            RootHandle::GlobalLarge(i) => self.g_larges[i].as_ref().expect("g_large").cell_ptr(),
            RootHandle::RawNode(i) => {
                let slot = self.raw_slots[i].expect("raw_slot");
                CellPtr::from_object_raw_value(raw_global_value(slot)).expect("object ptr")
            }
        }
    }

    fn mutate_edge(&mut self) {
        let Some(src) = self.pick_live() else {
            return;
        };
        let target = (self.rng.range(5) != 0)
            .then(|| self.pick_live_movable())
            .flatten();
        match self.nodes[src].kind {
            OracleKind::Movable => self.mutate_movable_edge(src, target),
            OracleKind::WeakMap => self.mutate_weak_map_edge(src),
            OracleKind::Large => self.mutate_large_edge(src, target),
            OracleKind::Perm => self.mutate_perm_edge(src, target),
        }
    }

    fn mutate_movable_edge(&mut self, src: usize, target: Option<usize>) {
        let slot = self.rng.range(4);
        let no_gc = self.heap.no_gc();
        let src_gc = gc_at::<ManagedCell<MovableNode>>(self.nodes[src].ptr, no_gc);
        let target_gc = target.map(|t| gc_at::<ManagedCell<MovableNode>>(self.nodes[t].ptr, no_gc));
        let node = src_gc.as_ref().value();
        match slot {
            0 => {
                self.nodes[src].strong[0] = target;
                match target_gc {
                    Some(t) => node.next.set(src_gc, t, &self.heap),
                    None => node.next.clear(),
                }
            }
            1 => {
                self.nodes[src].strong[1] = target;
                match target_gc {
                    Some(t) => node.alt.set(src_gc, t, &self.heap),
                    None => node.alt.clear(),
                }
            }
            2 => {
                self.nodes[src].strong[2] = target;
                let scalar = i32::try_from(src).expect("step fits in i32");
                let val = target_gc.map_or_else(|| Value::from_i32(scalar), crate::Gc::to_value);
                node.val.set(src_gc, val, &self.heap);
            }
            _ => {
                self.nodes[src].weak = target;
                node.weak.set(target_gc);
            }
        }
    }

    fn mutate_weak_map_edge(&mut self, src: usize) {
        let (Some(k), Some(v)) = (self.pick_live(), self.pick_live_movable()) else {
            return;
        };
        self.nodes[src].weak_map.insert(k, v);
        let wm = gc_at::<ManagedCell<HeapWeakMap>>(self.nodes[src].ptr, self.heap.no_gc());
        let _ = wm
            .as_ref()
            .value()
            .insert(self.nodes[k].ptr, raw_obj(self.nodes[v].ptr));
    }

    fn mutate_large_edge(&mut self, src: usize, target: Option<usize>) {
        self.nodes[src].strong[0] = target;
        let no_gc = self.heap.no_gc();
        let src_gc = gc_at::<ManagedCell<LargeRelocNode>>(self.nodes[src].ptr, no_gc);
        match target {
            Some(t) => src_gc.as_ref().value().child.set(
                src_gc,
                gc_at::<ManagedCell<MovableNode>>(self.nodes[t].ptr, no_gc),
                &self.heap,
            ),
            None => src_gc.as_ref().value().child.clear(),
        }
    }

    fn mutate_perm_edge(&mut self, src: usize, target: Option<usize>) {
        self.nodes[src].strong[0] = target;
        let no_gc = self.heap.no_gc();
        let src_gc = gc_at::<PermHolder>(self.nodes[src].ptr, no_gc);
        match target {
            Some(t) => src_gc.as_ref().child.set(
                src_gc,
                gc_at::<ManagedCell<MovableNode>>(self.nodes[t].ptr, no_gc),
                &self.heap,
            ),
            None => src_gc.as_ref().child.clear(),
        }
    }

    fn mutate_roots_or_pins(&mut self) {
        if self.rng.range(3) == 0 {
            if let Some(id) = self.pick_live() {
                if !self.nodes[id].pins.is_empty() && self.rng.range(2) == 0 {
                    self.nodes[id].pins.pop();
                } else if self.nodes[id].pins.len() < 2 {
                    let g = self.heap.pin_cell(self.nodes[id].ptr);
                    self.nodes[id].pins.push(g);
                }
            }
        } else if self.roots.len() > 3 && self.rng.range(2) == 0 {
            let idx = self.rng.range(self.roots.len());
            let (_, handle) = self.roots.swap_remove(idx);
            self.release_handle(handle);
        } else if let Some(id) = self.pick_live()
            && self.roots.len() < 32
        {
            self.add_root(id);
        }
    }

    fn compute_expected_live(&self, kind: GcKind, extra_local: Option<usize>) -> HashSet<usize> {
        let mut reachable = HashSet::new();
        let mut queue = VecDeque::new();
        for (id, node) in self.nodes.iter().enumerate() {
            let seed = match kind {
                GcKind::Minor => node.alive && node.old,
                GcKind::Full => node.alive && node.kind == OracleKind::Perm,
            };
            if seed && reachable.insert(id) {
                queue.push_back(id);
            }
        }
        for &(id, _) in &self.roots {
            if self.nodes[id].alive && reachable.insert(id) {
                queue.push_back(id);
            }
        }
        if let Some(id) = extra_local
            && self.nodes[id].alive
            && reachable.insert(id)
        {
            queue.push_back(id);
        }
        self.expand_expected(&mut reachable, &mut queue);
        reachable
    }

    fn expand_expected(&self, reachable: &mut HashSet<usize>, queue: &mut VecDeque<usize>) {
        loop {
            while let Some(id) = queue.pop_front() {
                for child in self.nodes[id].strong.iter().flatten().copied() {
                    if self.nodes[child].alive && reachable.insert(child) {
                        queue.push_back(child);
                    }
                }
            }
            let mut added = false;
            for (id, node) in self.nodes.iter().enumerate() {
                if !reachable.contains(&id) || node.kind != OracleKind::WeakMap {
                    continue;
                }
                for (&k, &v) in &node.weak_map {
                    if reachable.contains(&k) && self.nodes[v].alive && reachable.insert(v) {
                        queue.push_back(v);
                        added = true;
                    }
                }
            }
            if !added {
                break;
            }
        }
    }

    fn seed_discovered(
        &self,
        kind: GcKind,
        expected: &HashSet<usize>,
        local_seed: Option<(usize, CellPtr)>,
    ) -> (HashMap<usize, CellPtr>, VecDeque<usize>) {
        let mut discovered = HashMap::new();
        let mut queue = VecDeque::new();
        if let Some((id, ptr)) = local_seed
            && expected.contains(&id)
            && discovered.insert(id, ptr).is_none()
        {
            queue.push_back(id);
        }
        for &(id, handle) in &self.roots {
            if expected.contains(&id) {
                let p = self.handle_cell_ptr(handle);
                if discovered.insert(id, p).is_none() {
                    queue.push_back(id);
                }
            }
        }
        for (id, node) in self.nodes.iter().enumerate() {
            if !expected.contains(&id) {
                continue;
            }
            let immobile = match kind {
                GcKind::Minor => {
                    node.old
                        || matches!(node.kind, OracleKind::Perm | OracleKind::Large)
                        || !node.pins.is_empty()
                }
                GcKind::Full => {
                    matches!(node.kind, OracleKind::Perm | OracleKind::Large)
                        || !node.pins.is_empty()
                }
            };
            if immobile && discovered.insert(id, node.ptr).is_none() {
                queue.push_back(id);
            }
        }
        (discovered, queue)
    }

    fn discover_node_children(
        &self,
        id: usize,
        ptr: CellPtr,
        discovered: &mut HashMap<usize, CellPtr>,
        queue: &mut VecDeque<usize>,
    ) {
        let no_gc = self.heap.no_gc();
        let mut record = |child_opt: Option<usize>, actual: Option<CellPtr>| {
            if let Some(cid) = child_opt {
                let actual_ptr = actual.expect("live child edge must exist");
                if discovered.insert(cid, actual_ptr).is_none() {
                    queue.push_back(cid);
                }
            } else {
                assert_eq!(actual, None);
            }
        };
        match self.nodes[id].kind {
            OracleKind::Movable => {
                let node = gc_at::<ManagedCell<MovableNode>>(ptr, no_gc)
                    .as_ref()
                    .value();
                assert_eq!(node.id, id as u64);
                record(
                    self.nodes[id].strong[0],
                    node.next.get(no_gc).map(crate::Gc::cell_ptr),
                );
                record(
                    self.nodes[id].strong[1],
                    node.alt.get(no_gc).map(crate::Gc::cell_ptr),
                );
                record(self.nodes[id].strong[2], node.val.get(no_gc).as_cell_ptr());
            }
            OracleKind::Large => {
                let node = gc_at::<ManagedCell<LargeRelocNode>>(ptr, no_gc)
                    .as_ref()
                    .value();
                assert_eq!(node.id, id as u64);
                record(
                    self.nodes[id].strong[0],
                    node.child.get(no_gc).map(crate::Gc::cell_ptr),
                );
            }
            OracleKind::Perm => {
                let node = gc_at::<PermHolder>(ptr, no_gc).as_ref();
                assert_eq!(node.id, id as u64);
                record(
                    self.nodes[id].strong[0],
                    node.child.get(no_gc).map(crate::Gc::cell_ptr),
                );
            }
            OracleKind::WeakMap => {}
        }
    }

    fn refresh_live_ptrs(
        &mut self,
        kind: GcKind,
        expected: &HashSet<usize>,
        local_seed: Option<(usize, CellPtr)>,
    ) {
        let (mut discovered, mut queue) = self.seed_discovered(kind, expected, local_seed);
        loop {
            while let Some(id) = queue.pop_front() {
                let ptr = discovered[&id];
                self.discover_node_children(id, ptr, &mut discovered, &mut queue);
            }
            let mut added = false;
            let no_gc = self.heap.no_gc();
            for (id, node) in self.nodes.iter().enumerate() {
                if node.kind != OracleKind::WeakMap {
                    continue;
                }
                let Some(&map_ptr) = discovered.get(&id) else {
                    continue;
                };
                let wm = gc_at::<ManagedCell<HeapWeakMap>>(map_ptr, no_gc)
                    .as_ref()
                    .value();
                for (&k, &v) in &node.weak_map {
                    if let Some(&k_ptr) = discovered.get(&k) {
                        let v_ptr = wm
                            .get(k_ptr)
                            .and_then(CellPtr::from_object_raw_value)
                            .expect("ephemeron value live");
                        if discovered.insert(v, v_ptr).is_none() {
                            queue.push_back(v);
                            added = true;
                        }
                    }
                }
            }
            if !added {
                break;
            }
        }
        assert_eq!(
            discovered.len(),
            expected.len(),
            "all live nodes discovered"
        );
        for (&id, &new_ptr) in &discovered {
            let node = &mut self.nodes[id];
            let must_stay = matches!(node.kind, OracleKind::Large | OracleKind::Perm)
                || !node.pins.is_empty()
                || (kind == GcKind::Minor && node.old);
            if must_stay {
                assert_eq!(new_ptr, node.ptr, "immobile node {id} unexpectedly moved");
            }
            node.ptr = new_ptr;
        }
    }

    fn collect_and_check(&mut self, kind: GcKind, use_temp_local: bool) {
        let local_id = use_temp_local.then(|| self.pick_live_movable()).flatten();
        let expected = self.compute_expected_live(kind, local_id);
        let prev_fin: HashSet<u64> = self.finalized_ids.borrow().iter().copied().collect();

        let local_seed = self.heap.scope(|heap, scope| {
            let local_handle = local_id.map(|id| {
                let gc = gc_at::<ManagedCell<MovableNode>>(self.nodes[id].ptr, heap.no_gc());
                (id, scope.root(gc))
            });
            match kind {
                GcKind::Minor => heap.collect_minor_with_verify(&[]),
                GcKind::Full => heap.collect_with_verify(&[]),
            }
            local_handle.map(|(id, l)| {
                assert_eq!(l.get(heap.no_gc()).as_ref().value().id, id as u64);
                (id, l.cell_ptr())
            })
        });

        self.refresh_live_ptrs(kind, &expected, local_seed);
        self.finish_post_gc_check(&expected, &prev_fin);
    }

    fn finish_post_gc_check(&mut self, expected: &HashSet<usize>, prev_fin: &HashSet<u64>) {
        let new_fin: HashSet<u64> = self.finalized_ids.borrow().iter().copied().collect();
        let mut next_live = Vec::new();
        let mut newly_dead_fin = HashSet::new();
        for (id, node) in self.nodes.iter_mut().enumerate() {
            if !node.alive {
                continue;
            }
            if expected.contains(&id) {
                node.old = true;
                assert!(self.heap.is_old(node.ptr), "survivor {id} must be old");
                next_live.push(id);
            } else {
                node.alive = false;
                node.old = false;
                node.pins.clear();
                if matches!(node.kind, OracleKind::Movable | OracleKind::Large) {
                    newly_dead_fin.insert(id as u64);
                }
            }
        }
        self.verify_weak_and_ephemeron_state(expected);

        let delta: HashSet<u64> = new_fin.difference(prev_fin).copied().collect();
        assert_eq!(delta, newly_dead_fin, "finalizer delta mismatch");
        let mut expected_tokens = HashSet::new();
        self.fin_regs.retain(|&(id, tok)| {
            let keep = expected.contains(&id);
            if !keep {
                expected_tokens.insert(tok);
            }
            keep
        });
        let actual_tokens: HashSet<u64> = self
            .heap
            .take_pending_cleanups()
            .into_iter()
            .map(|t| t.0)
            .collect();
        assert_eq!(actual_tokens, expected_tokens);

        self.live_ids = next_live;
        let s = self.heap.stats();
        assert_eq!(s.live_bytes + s.reclaimed_bytes, s.allocated_bytes);
        assert_eq!(
            s.old_live_bytes + s.young_allocated_bytes + s.perm_bytes,
            s.live_bytes
        );
    }

    fn verify_weak_and_ephemeron_state(&mut self, expected: &HashSet<usize>) {
        let ptrs: Vec<CellPtr> = self.nodes.iter().map(|n| n.ptr).collect();
        let no_gc = self.heap.no_gc();
        for (id, node) in self.nodes.iter_mut().enumerate() {
            if !node.alive {
                continue;
            }
            match node.kind {
                OracleKind::Movable => {
                    if node.weak.is_some_and(|t| !expected.contains(&t)) {
                        node.weak = None;
                    }
                    let actual = gc_at::<ManagedCell<MovableNode>>(node.ptr, no_gc)
                        .as_ref()
                        .value()
                        .weak
                        .get(no_gc)
                        .map(crate::Gc::cell_ptr);
                    assert_eq!(actual, node.weak.map(|t| ptrs[t]), "weak mismatch on {id}");
                }
                OracleKind::WeakMap => {
                    node.weak_map.retain(|k, _| expected.contains(k));
                    let wm = gc_at::<ManagedCell<HeapWeakMap>>(node.ptr, no_gc)
                        .as_ref()
                        .value();
                    assert_eq!(wm.len(), node.weak_map.len());
                    for (&k, &v) in &node.weak_map {
                        assert_eq!(wm.get(ptrs[k]), Some(raw_obj(ptrs[v])));
                    }
                }
                OracleKind::Large | OracleKind::Perm => {}
            }
        }
    }

    fn clear_all_roots_and_perm_edges(&mut self) {
        let roots = core::mem::take(&mut self.roots);
        for (_, handle) in roots {
            self.release_handle(handle);
        }
        for node in &mut self.nodes {
            node.pins.clear();
            if node.kind == OracleKind::Perm {
                node.strong[0] = None;
                self.heap
                    .cell_ref(node.ptr)
                    .expect("perm")
                    .downcast_ref::<PermHolder>(&PERM_HOLDER_SHAPE)
                    .expect("PermHolder")
                    .child
                    .clear();
            }
        }
    }
}

#[test]
fn randomized_moving_gc_oracle_3000_steps() {
    let mut oracle = MovingOracle::new(0xBEEF_F00D_2026_1204u64);
    for step in 1..=3_000usize {
        match oracle.rng.range(10) {
            0..=3 => oracle.spawn(),
            4..=7 => oracle.mutate_edge(),
            8..=9 => oracle.mutate_roots_or_pins(),
            _ => unreachable!("range(10) yields 0..10"),
        }
        if step % 90 == 0 {
            oracle.collect_and_check(GcKind::Full, true);
        } else if step % 20 == 0 {
            oracle.collect_and_check(GcKind::Minor, true);
        }
    }
    let stats = oracle.heap.stats();
    assert!(stats.minor_collections >= 100 && stats.full_collections >= 30);
    assert!(stats.moved_objects > 500 && stats.moved_bytes > 0);
    assert_eq!(
        oracle.heap.space_of(
            oracle
                .nodes
                .iter()
                .find(|n| n.kind == OracleKind::Perm)
                .expect("perm node allocated")
                .ptr
        ),
        Some(CellSpace::Perm)
    );

    oracle.clear_all_roots_and_perm_edges();
    oracle.collect_and_check(GcKind::Full, false);

    let expected_fin = oracle
        .nodes
        .iter()
        .filter(|n| matches!(n.kind, OracleKind::Movable | OracleKind::Large))
        .count();
    let perm_count = oracle
        .nodes
        .iter()
        .filter(|n| n.kind == OracleKind::Perm)
        .count();
    assert_eq!(oracle.live_ids.len(), perm_count);
    assert_eq!(oracle.finalized_count.get(), expected_fin);

    let final_ids = Rc::clone(&oracle.finalized_ids);
    let final_cnt = Rc::clone(&oracle.finalized_count);
    drop(oracle);
    assert_eq!(Rc::strong_count(&final_cnt), 1);
    assert_eq!(Rc::strong_count(&final_ids), 1);
    let mut counts = HashMap::<u64, usize>::new();
    for &id in final_ids.borrow().iter() {
        *counts.entry(id).or_default() += 1;
    }
    assert!(
        counts.values().all(|&c| c == 1),
        "each finalizer must run exactly once"
    );
}

// ---------------------------------------------------------------------------
// 6. J2b-1: Move-safe O(1) identity-hash index in `HeapWeakMap`
// ---------------------------------------------------------------------------

const COLLISION_HASH_A: u32 = 0xDEAD_BEEF;
const COLLISION_HASH_B: u32 = 0xCAFE_BABE;

struct HashedEntrySpec {
    key: Global<ManagedCell<MovableNode>>,
    hash: u32,
    expected_scalar: Option<i32>,
    expected_obj_id: Option<u64>,
    last_key_ptr: CellPtr,
    last_val_ptr: Option<CellPtr>,
}

fn verify_hashed_entries(
    heap: &Heap,
    map: &Global<ManagedCell<HeapWeakMap>>,
    live: &mut [HashedEntrySpec],
    relocate_from: usize,
) {
    let no_gc = heap.no_gc();
    let wm = map.get(no_gc).as_ref().value();
    assert_eq!(wm.len(), live.len());
    for (idx, spec) in live.iter_mut().enumerate() {
        let expect_relocated = idx >= relocate_from;
        let cur_key = spec.key.cell_ptr();
        if expect_relocated {
            assert_ne!(
                cur_key, spec.last_key_ptr,
                "move_all GC must relocate weak-map key"
            );
        }
        spec.last_key_ptr = cur_key;
        assert!(wm.contains_key_hashed(cur_key, spec.hash));
        let raw = wm
            .get_hashed(cur_key, spec.hash)
            .expect("live key must be found via stable identity hash");
        if let Some(expected) = spec.expected_scalar {
            assert_eq!(raw, RawValue::from_i32(expected));
        } else if let Some(expected_id) = spec.expected_obj_id {
            let val_cell = Value::from_raw_checked(raw, no_gc)
                .and_then(|v| v.as_gc::<ManagedCell<MovableNode>>(no_gc))
                .expect("ephemeron value object must stay live");
            let cur_val = val_cell.cell_ptr();
            if expect_relocated && let Some(prev_val) = spec.last_val_ptr {
                assert_ne!(cur_val, prev_val, "move_all GC must relocate value object");
            }
            spec.last_val_ptr = Some(cur_val);
            assert_eq!(val_cell.as_ref().value().id, expected_id);
        }
    }
}

fn insert_legacy_unhashed_entries(
    heap: &mut Heap,
    scope: &crate::Scope<'_>,
    map: Local<'_, ManagedCell<HeapWeakMap>>,
    drops: &Rc<Cell<usize>>,
    live: &mut Vec<HashedEntrySpec>,
) -> usize {
    for j in 0..2usize {
        let id = u64::try_from(500 + j).expect("u64");
        let key = heap.alloc_managed(scope, MovableNode::new(id, drops, None));
        let wm = map.get(heap.no_gc()).as_ref().value();
        let scalar = i32::try_from(700 + j).expect("i32");
        assert_eq!(wm.insert(key.cell_ptr(), RawValue::from_i32(scalar)), None);
        let hash = 0x2000_0000 + u32::try_from(j).expect("u32");
        assert_eq!(
            wm.get_hashed(key.cell_ptr(), hash),
            Some(RawValue::from_i32(scalar))
        );
        if j == 0 {
            assert_eq!(
                wm.insert_hashed(key.cell_ptr(), hash, RawValue::from_i32(777)),
                Some(RawValue::from_i32(scalar))
            );
        }
        live.push(HashedEntrySpec {
            key: heap.make_global(key.get(heap.no_gc())),
            hash,
            expected_scalar: Some(if j == 0 { 777 } else { scalar }),
            expected_obj_id: None,
            last_key_ptr: key.cell_ptr(),
            last_val_ptr: None,
        });
    }
    2
}

fn populate_large_hashed_weak_map(
    heap: &mut Heap,
    drops: &Rc<Cell<usize>>,
) -> (
    Global<ManagedCell<HeapWeakMap>>,
    Vec<HashedEntrySpec>,
    usize,
) {
    let mut allocated_nodes = 0usize;
    let (map_global, live) = heap.scope(|heap, scope| {
        let map = heap.alloc_managed(scope, HeapWeakMap::new());
        let mut live = Vec::new();
        for i in 0..240usize {
            let id = u64::try_from(i + 1).expect("u64");
            let key = heap.alloc_managed(scope, MovableNode::new(id, drops, None));
            allocated_nodes += 1;
            let (hash, keep) = if i < 40 {
                (COLLISION_HASH_A, i < 30)
            } else if i < 80 {
                (COLLISION_HASH_B, i < 70)
            } else {
                (0x1000_0000 + u32::try_from(i).expect("u32"), i % 2 == 0)
            };
            let (raw_val, expected_scalar, expected_obj_id, val_ptr) = if i % 4 == 0 {
                let val_id = 10_000 + id;
                let v = heap.alloc_managed(scope, MovableNode::new(val_id, drops, None));
                allocated_nodes += 1;
                (
                    v.get(heap.no_gc()).to_raw_value(),
                    None,
                    Some(val_id),
                    Some(v.cell_ptr()),
                )
            } else {
                let scalar = i32::try_from(i * 3 + 7).expect("i32");
                (RawValue::from_i32(scalar), Some(scalar), None, None)
            };
            let wm = map.get(heap.no_gc()).as_ref().value();
            assert_eq!(wm.insert_hashed(key.cell_ptr(), hash, raw_val), None);
            if i == 0 {
                assert_eq!(
                    wm.insert_hashed(key.cell_ptr(), hash, RawValue::from_i32(-1)),
                    Some(raw_val)
                );
                assert_eq!(
                    wm.insert_hashed(key.cell_ptr(), hash, raw_val),
                    Some(RawValue::from_i32(-1))
                );
            }
            assert_eq!(wm.is_indexed(), i >= 16);
            if keep {
                live.push(HashedEntrySpec {
                    key: heap.make_global(key.get(heap.no_gc())),
                    hash,
                    expected_scalar,
                    expected_obj_id,
                    last_key_ptr: key.cell_ptr(),
                    last_val_ptr: val_ptr,
                });
            }
        }
        allocated_nodes += insert_legacy_unhashed_entries(heap, scope, map, drops, &mut live);
        let wm = map.get(heap.no_gc()).as_ref().value();
        assert!(wm.is_indexed() && wm.bucket_count() < wm.len());
        (heap.make_global(map.get(heap.no_gc())), live)
    });
    (map_global, live, allocated_nodes)
}

fn append_young_colliding_entries(
    heap: &mut Heap,
    map_global: &Global<ManagedCell<HeapWeakMap>>,
    drops: &Rc<Cell<usize>>,
    live: &mut Vec<HashedEntrySpec>,
) -> usize {
    heap.scope(|heap, scope| {
        for j in 0..12usize {
            let id = u64::try_from(900 + j).expect("u64");
            let k = heap.alloc_managed(scope, MovableNode::new(id, drops, None));
            let hash = if j % 2 == 0 {
                COLLISION_HASH_A
            } else {
                COLLISION_HASH_B
            };
            let scalar = i32::try_from(9000 + j).expect("i32");
            let wm = map_global.get(heap.no_gc()).as_ref().value();
            assert_eq!(
                wm.insert_hashed(k.cell_ptr(), hash, RawValue::from_i32(scalar)),
                None
            );
            live.push(HashedEntrySpec {
                key: heap.make_global(k.get(heap.no_gc())),
                hash,
                expected_scalar: Some(scalar),
                expected_obj_id: None,
                last_key_ptr: k.cell_ptr(),
                last_val_ptr: None,
            });
        }
    });
    12
}

#[test]
fn heap_weak_map_identity_hash_index_survives_moving_gc_and_collisions() {
    let drops = Rc::new(Cell::new(0usize));
    let mut heap = Heap::new();
    heap.set_move_all(true);
    heap.set_verify_on_gc(true);

    let (map_global, mut live, mut total_nodes) = populate_large_hashed_weak_map(&mut heap, &drops);
    let mut prev_map_ptr = map_global.cell_ptr();

    // Minor GC followed by two full GCs under `move_all`: every key, value object, and map moves.
    for round in 0..3usize {
        if round == 0 {
            heap.collect_minor_with_verify(&[]);
        } else {
            heap.collect_with_verify(&[]);
        }
        let cur_map_ptr = map_global.cell_ptr();
        assert_ne!(cur_map_ptr, prev_map_ptr, "map itself must relocate");
        prev_map_ptr = cur_map_ptr;
        verify_hashed_entries(&heap, &map_global, &mut live, 0);
    }

    // Remove a mix of colliding and unique entries using `remove_hashed`.
    let mut removed_count = 0usize;
    let mut kept = Vec::with_capacity(live.len());
    for (idx, spec) in live.into_iter().enumerate() {
        if (idx < 15) || (30..45).contains(&idx) || (70..90).contains(&idx) {
            let wm = map_global.get(heap.no_gc()).as_ref().value();
            assert!(wm.remove_hashed(spec.key.cell_ptr(), spec.hash).is_some());
            assert!(!wm.contains_key_hashed(spec.key.cell_ptr(), spec.hash));
            assert_eq!(wm.get_hashed(spec.key.cell_ptr(), spec.hash), None);
            removed_count += 1;
        } else {
            kept.push(spec);
        }
    }
    assert_eq!(removed_count, 50);
    live = kept;
    let old_count = live.len();
    verify_hashed_entries(&heap, &map_global, &mut live, usize::MAX);

    // Insert new young colliding keys reusing vacated slots, then run minor moving GC
    // (minor GC relocates the newly added young keys while leaving promoted old keys in place).
    total_nodes += append_young_colliding_entries(&mut heap, &map_global, &drops, &mut live);
    heap.collect_minor_with_verify(&[]);
    verify_hashed_entries(&heap, &map_global, &mut live, old_count);

    // Compact shrinks backing slots exactly to live count while preserving all colliding keys.
    {
        let wm = map_global.get(heap.no_gc()).as_ref().value();
        assert!(wm.raw_slot_count() > wm.len());
        wm.compact();
        assert_eq!(wm.raw_slot_count(), live.len());
        assert!(wm.is_indexed());
    }
    heap.collect_with_verify(&[]);
    verify_hashed_entries(&heap, &map_global, &mut live, 0);

    // Drop down to 10 survivors and verify compact returns to linear mode.
    live.truncate(10);
    heap.collect_with_verify(&[]);
    {
        let wm = map_global.get(heap.no_gc()).as_ref().value();
        assert_eq!(wm.len(), 10);
        wm.compact();
        assert_eq!(wm.raw_slot_count(), 10);
        assert!(!wm.is_indexed(), "compacting to <= 16 drops hash index");
    }
    verify_hashed_entries(&heap, &map_global, &mut live, usize::MAX);

    drop(live);
    drop(map_global);
    heap.collect_with_verify(&[]);
    assert_eq!(heap.stats().live_bytes, 0);
    assert_eq!(drops.get(), total_nodes);
}

#[test]
fn lazy_finalizer_survives_moving_gc_and_skips_unregistered_cells() {
    use crate::raw::{CellKind, CellRef, CellShape, SizeRule, untyped_cell_type_id};
    use core::sync::atomic::{AtomicUsize, Ordering};

    static LAZY_FIN_COUNT: AtomicUsize = AtomicUsize::new(0);
    fn lazy_size(_cell: CellRef<'_>) -> usize {
        32
    }
    fn lazy_trace(_cell: CellRef<'_>, _visitor: &mut Visitor) {}
    fn lazy_fin(_cell: CellRef<'_>) {
        LAZY_FIN_COUNT.fetch_add(1, Ordering::Relaxed);
    }
    static LAZY_KIND: CellKind = CellKind {
        name: "LazyFinTestCell",
        size: SizeRule::Dynamic(lazy_size),
        trace: lazy_trace,
        finalize: Some(lazy_fin),
        type_id: untyped_cell_type_id,
    };
    static LAZY_SHAPE: CellShape = CellShape { kind: &LAZY_KIND };

    LAZY_FIN_COUNT.store(0, Ordering::Relaxed);
    let mut heap = Heap::with_config(HeapConfig {
        gc_threshold_bytes: 16 * 1024,
        max_pooled_blocks: 4,
        growth_factor_percent: 200,
    });
    heap.set_move_all(true);
    heap.set_verify_on_gc(true);

    // 1. Unregistered lazy-fin cells die with zero finalizer invocations.
    for _ in 0..8 {
        let _ = heap.alloc_dynamic_raw_lazy_fin(&LAZY_SHAPE, 32, |_| {});
    }
    heap.collect_minor_with_verify(&[]);
    assert_eq!(LAZY_FIN_COUNT.load(Ordering::Relaxed), 0);

    // 2. Registered lazy-fin cells survive relocation and finalize exactly once on death.
    let c1 = heap.alloc_dynamic_raw_lazy_fin(&LAZY_SHAPE, 32, |_| {});
    let c2 = heap.alloc_dynamic_raw_lazy_fin(&LAZY_SHAPE, 32, |_| {});
    crate::register_cell_finalizer(c1);
    // Idempotent second registration must not double-finalize.
    crate::register_cell_finalizer(c1);
    let root1 = crate::raw_global_from_cell(c1);
    // c2 is intentionally unregistered and unrooted -> dies with 0 finalizers.
    let _ = c2;
    heap.collect_minor_with_verify(&[]);
    assert_eq!(LAZY_FIN_COUNT.load(Ordering::Relaxed), 0);
    let moved1 = crate::raw_global_cell_ptr(root1).expect("rooted cell survived");
    assert_ne!(moved1, c1, "move_all must relocate registered cell");

    // Full moving GC keeps finalizer registered across another move.
    heap.collect_with_verify(&[]);
    assert_eq!(LAZY_FIN_COUNT.load(Ordering::Relaxed), 0);

    let _ = drop_raw_global(root1);
    heap.collect_with_verify(&[]);
    assert_eq!(LAZY_FIN_COUNT.load(Ordering::Relaxed), 1);
}

#[test]
fn full_gc_compacts_honeycomb_sparse_byte_blocks() {
    const PAIRS: usize = 520;

    #[derive(boa_heap::Trace)]
    struct TinySurvivor {
        id: u64,
    }

    #[derive(boa_heap::Trace)]
    struct LineFiller {
        #[boa_heap(ignore)]
        _pad: [u8; 224],
    }

    let mut heap = Heap::with_config(HeapConfig {
        gc_threshold_bytes: 1024 * 1024,
        max_pooled_blocks: 4,
        growth_factor_percent: 200,
    });
    heap.set_move_all(false);
    heap.set_verify_on_gc(true);

    // Pair one 16-byte survivor with one ~240-byte filler per 256-byte line across >= 4 blocks
    // (~128 lines per 32 KiB block), promote everything to the old generation, then drop only
    // the fillers so every line stays marked (> 75% live lines, zero holes) while true live bytes
    // per block sit below 10% of usable block capacity.
    let mut survivors = Vec::with_capacity(PAIRS);
    let mut fillers = Vec::with_capacity(PAIRS);
    for i in 0..PAIRS {
        let (s, f) = heap.scope(|heap, scope| {
            let s = heap.alloc_managed(scope, TinySurvivor { id: i as u64 });
            let f = heap.alloc_managed(scope, LineFiller { _pad: [0u8; 224] });
            let ng = heap.no_gc();
            (heap.make_global(s.get(ng)), heap.make_global(f.get(ng)))
        });
        survivors.push(s);
        fillers.push(f);
    }

    // Promote survivors + fillers together into old-generation blocks.
    heap.collect_minor_with_verify(&[]);
    let blocks_before = heap.stats().immix_blocks;
    assert!(
        blocks_before >= 4,
        "expected honeycomb fixture to span >= 4 blocks, got {blocks_before}"
    );

    // Kill all fillers while leaving one TinySurvivor pinned in every 256-byte line.
    drop(fillers);

    let moved_before = heap.stats().moved_objects;
    heap.collect_with_verify(&[]);
    heap.trim_free_pools(0);
    let stats_after = heap.stats();
    assert!(
        stats_after.moved_objects > moved_before,
        "full GC must compact honeycomb-fragmented blocks: {stats_after:?}"
    );
    assert!(
        stats_after.immix_blocks <= 2 && stats_after.immix_blocks < blocks_before,
        "expected honeycomb blocks ({blocks_before}) compacted into <= 2 blocks, got {}",
        stats_after.immix_blocks
    );

    let ng = heap.no_gc();
    for (i, g) in survivors.iter().enumerate() {
        assert_eq!(g.get(ng).as_ref().value().id, i as u64);
    }
}

#[test]
fn immobile_raw_global_slot_pinning_clone_reuse_and_weak_isolation() {
    use crate::raw::{
        clone_raw_global, drop_raw_global, drop_raw_weak, raw_global_cell_ptr,
        raw_global_from_cell, raw_global_from_cell_immobile, raw_weak_cell_ptr, raw_weak_from_cell,
    };

    let mut heap = Heap::with_config(HeapConfig {
        gc_threshold_bytes: 1024 * 1024,
        max_pooled_blocks: 0,
        growth_factor_percent: 200,
    });
    heap.set_generational(true);
    heap.set_move_all(true);
    heap.set_verify_on_gc(true);

    // 1. Same cell held by both a regular global slot and an immobile global slot stays pinned
    //    across both minor and full move_all collections, and resumes moving once unpinned.
    let shared_cell = heap.alloc_managed_raw(100u64);
    let regular_slot = raw_global_from_cell(shared_cell);
    let immobile_slot = raw_global_from_cell_immobile(shared_cell);
    let immobile_clone = clone_raw_global(immobile_slot);
    let weak_slot = raw_weak_from_cell(shared_cell);

    // Dropping one handle of a cloned immobile slot keeps the shared slot live and immobile.
    assert_eq!(drop_raw_global(immobile_slot), 1);

    heap.collect_minor_with_verify(&[]);
    assert_eq!(raw_global_cell_ptr(immobile_clone), Some(shared_cell));
    assert_eq!(raw_global_cell_ptr(regular_slot), Some(shared_cell));
    assert_eq!(raw_weak_cell_ptr(weak_slot), Some(shared_cell));

    heap.collect_with_verify(&[]);
    assert_eq!(raw_global_cell_ptr(immobile_clone), Some(shared_cell));
    assert_eq!(raw_global_cell_ptr(regular_slot), Some(shared_cell));
    assert_eq!(raw_weak_cell_ptr(weak_slot), Some(shared_cell));

    // Release the final immobile handle; the slot returns to the free list and must not leak
    // `FLAG_IMMOBILE` onto a subsequent regular allocation that reuses it.
    let freed_slot_addr = immobile_clone.addr();
    assert_eq!(drop_raw_global(immobile_clone), 0);

    let reused_cell = heap.alloc_managed_raw(200u64);
    let reused_regular_slot = raw_global_from_cell(reused_cell);
    assert_eq!(
        reused_regular_slot.addr(),
        freed_slot_addr,
        "regular allocation should reuse the just-freed immobile slot"
    );

    // After unpinning, both the previously-shared cell and the reused regular slot's target move.
    heap.collect_with_verify(&[]);
    let moved_shared = raw_global_cell_ptr(regular_slot).expect("regular slot still live");
    let moved_reused = raw_global_cell_ptr(reused_regular_slot).expect("reused slot still live");
    assert_ne!(
        moved_shared, shared_cell,
        "cell should become movable again once all immobile slots are dropped"
    );
    assert_ne!(
        moved_reused, reused_cell,
        "reused slot must not inherit FLAG_IMMOBILE from a prior immobile slot"
    );
    assert_eq!(
        raw_weak_cell_ptr(weak_slot),
        Some(moved_shared),
        "weak slot must track the relocated cell after unpinning"
    );

    // Dropping the regular strong root lets full GC collect the cell and clear the weak slot.
    assert_eq!(drop_raw_global(regular_slot), 0);
    assert_eq!(drop_raw_global(reused_regular_slot), 0);
    heap.collect_with_verify(&[]);
    assert_eq!(
        raw_weak_cell_ptr(weak_slot),
        None,
        "weak slot must clear once all strong/immobile roots are dropped"
    );
    assert_eq!(drop_raw_weak(weak_slot), 0);
    assert!(heap.verify(&[]).is_ok());
}
