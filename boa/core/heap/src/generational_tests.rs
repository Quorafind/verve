//! Unit tests and 3,000-step randomized generational graph oracle for J2a sticky minor GC.

#![forbid(unsafe_code)]
#![allow(clippy::large_stack_arrays)]

use core::cell::{Cell, RefCell};
use core::mem::size_of;
use std::collections::{HashMap, HashSet, VecDeque};
use std::rc::Rc;

use crate::{
    CellHeader, CellKind, CellPtr, CellRef, CellShape, CellSpace, FinalizationToken, GcKind, Heap,
    HeapConfig, HeapValue, HeapWeakMap, LARGE_THRESHOLD, LINE_SIZE, ManagedCell, Member, RawValue,
    SizeRule, Trace, Value, VerifyError, Visitor, WeakMember, WeakSlot, untyped_cell_type_id,
};

// ---------------------------------------------------------------------------
// Test fixtures: trace-counted nodes, drop guards, cross-line/large/weak cells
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

struct TrackedNode {
    id: u64,
    next: Member<ManagedCell<TrackedNode>>,
    extra: HeapValue,
    trace_hits: Rc<Cell<usize>>,
    _drop: DropCounter,
}

impl TrackedNode {
    fn new(id: u64, traces: &Rc<Cell<usize>>, drops: &Rc<Cell<usize>>) -> Self {
        Self {
            id,
            next: Member::null(),
            extra: HeapValue::undefined(),
            trace_hits: Rc::clone(traces),
            _drop: DropCounter {
                count: Rc::clone(drops),
                log: None,
            },
        }
    }
}

impl Trace for TrackedNode {
    fn trace(&self, visitor: &mut Visitor) {
        self.trace_hits.set(self.trace_hits.get() + 1);
        self.next.trace(visitor);
        self.extra.trace(visitor);
    }
}

struct WeakOnlyNode {
    weak: WeakMember<ManagedCell<TrackedNode>>,
}

impl Trace for WeakOnlyNode {
    fn trace(&self, visitor: &mut Visitor) {
        self.weak.trace(visitor);
    }
}

#[repr(C)]
struct RawLink {
    header: CellHeader,
    _id: u64,
    next: Cell<Option<CellPtr>>,
    alt: Cell<Option<CellPtr>>,
}

static RAW_LINK_KIND: CellKind = CellKind {
    name: "GenRawLink",
    size: SizeRule::Fixed(size_of::<RawLink>()),
    trace: trace_raw_link,
    finalize: None,
    type_id: untyped_cell_type_id,
};
static RAW_LINK_SHAPE: CellShape = CellShape {
    kind: &RAW_LINK_KIND,
};

fn trace_raw_link(cell: CellRef<'_>, visitor: &mut Visitor) {
    let node = cell
        .downcast_ref::<RawLink>(&RAW_LINK_SHAPE)
        .expect("GenRawLink");
    if let Some(next) = node.next.get() {
        visitor.visit_cell(next);
    }
    if let Some(alt) = node.alt.get() {
        visitor.visit_cell(alt);
    }
}

fn alloc_raw_link(heap: &mut Heap, id: u64) -> CellPtr {
    heap.alloc_fixed(
        &RAW_LINK_SHAPE,
        RawLink {
            header: CellHeader::new(&RAW_LINK_SHAPE),
            _id: id,
            next: Cell::new(None),
            alt: Cell::new(None),
        },
    )
}

#[repr(C)]
struct MediumCell {
    header: CellHeader,
    tag: u64,
    payload: [u8; 600],
}

static MEDIUM_KIND: CellKind = CellKind {
    name: "GenMediumCell",
    size: SizeRule::Fixed(size_of::<MediumCell>()),
    trace: |_, _| {},
    finalize: None,
    type_id: untyped_cell_type_id,
};
static MEDIUM_SHAPE: CellShape = CellShape { kind: &MEDIUM_KIND };

#[repr(C)]
struct LargeCellNode {
    header: CellHeader,
    _id: u64,
    child: Cell<Option<CellPtr>>,
    guard: Cell<Option<DropCounter>>,
    payload: [u8; LARGE_THRESHOLD + 64],
}

static LARGE_KIND: CellKind = CellKind {
    name: "GenLargeNode",
    size: SizeRule::Fixed(size_of::<LargeCellNode>()),
    trace: trace_large_node,
    finalize: Some(finalize_large_node),
    type_id: untyped_cell_type_id,
};
static LARGE_SHAPE: CellShape = CellShape { kind: &LARGE_KIND };

fn trace_large_node(cell: CellRef<'_>, visitor: &mut Visitor) {
    let node = cell
        .downcast_ref::<LargeCellNode>(&LARGE_SHAPE)
        .expect("GenLargeNode");
    if let Some(child) = node.child.get() {
        visitor.visit_cell(child);
    }
}

fn finalize_large_node(cell: CellRef<'_>) {
    let node = cell
        .downcast_ref::<LargeCellNode>(&LARGE_SHAPE)
        .expect("GenLargeNode");
    drop(node.guard.take());
}

fn alloc_large_node(
    heap: &mut Heap,
    id: u64,
    drops: &Rc<Cell<usize>>,
    log: Option<&Rc<RefCell<Vec<u64>>>>,
) -> CellPtr {
    assert!(size_of::<LargeCellNode>() > LARGE_THRESHOLD);
    heap.alloc_fixed(
        &LARGE_SHAPE,
        LargeCellNode {
            header: CellHeader::new(&LARGE_SHAPE),
            _id: id,
            child: Cell::new(None),
            guard: Cell::new(Some(DropCounter {
                count: Rc::clone(drops),
                log: log.map(|l| (Rc::clone(l), id)),
            })),
            payload: [0x5A; LARGE_THRESHOLD + 64],
        },
    )
}

#[repr(C)]
struct WeakBox {
    header: CellHeader,
    weak: WeakSlot,
}

static WEAK_BOX_KIND: CellKind = CellKind {
    name: "GenWeakBox",
    size: SizeRule::Fixed(size_of::<WeakBox>()),
    trace: trace_weak_box,
    finalize: None,
    type_id: untyped_cell_type_id,
};
static WEAK_BOX_SHAPE: CellShape = CellShape {
    kind: &WEAK_BOX_KIND,
};

fn trace_weak_box(cell: CellRef<'_>, visitor: &mut Visitor) {
    let wb = cell
        .downcast_ref::<WeakBox>(&WEAK_BOX_SHAPE)
        .expect("GenWeakBox");
    visitor.visit_weak_slot(cell.weak_slot_ref(&wb.weak));
}

const EPH_CAP: usize = 4;

#[repr(C)]
struct EphTable {
    header: CellHeader,
    keys: [WeakSlot; EPH_CAP],
    vals: [WeakSlot; EPH_CAP],
}

static EPH_KIND: CellKind = CellKind {
    name: "GenEphTable",
    size: SizeRule::Fixed(size_of::<EphTable>()),
    trace: trace_eph_table,
    finalize: None,
    type_id: untyped_cell_type_id,
};
static EPH_SHAPE: CellShape = CellShape { kind: &EPH_KIND };

fn trace_eph_table(cell: CellRef<'_>, visitor: &mut Visitor) {
    let table = cell
        .downcast_ref::<EphTable>(&EPH_SHAPE)
        .expect("GenEphTable");
    for idx in 0..EPH_CAP {
        visitor.visit_ephemeron_slots(
            cell.weak_slot_ref(&table.keys[idx]),
            cell.weak_slot_ref(&table.vals[idx]),
        );
    }
}

#[repr(C)]
struct FinNode {
    header: CellHeader,
    guard: Cell<Option<DropCounter>>,
}

static FIN_KIND: CellKind = CellKind {
    name: "GenFinNode",
    size: SizeRule::Fixed(size_of::<FinNode>()),
    trace: |_, _| {},
    finalize: Some(finalize_fin_node),
    type_id: untyped_cell_type_id,
};
static FIN_SHAPE: CellShape = CellShape { kind: &FIN_KIND };

fn finalize_fin_node(cell: CellRef<'_>) {
    let node = cell
        .downcast_ref::<FinNode>(&FIN_SHAPE)
        .expect("GenFinNode");
    drop(node.guard.take());
}

fn raw_object_value(ptr: CellPtr) -> RawValue {
    ptr.to_raw_value().expect("48-bit aligned cell pointer")
}

// ---------------------------------------------------------------------------
// 1. Sticky promotion, old-generation trace pruning, and young-only drop
// ---------------------------------------------------------------------------

fn build_old_chain(
    heap: &mut Heap,
    len: u64,
    traces: &Rc<Cell<usize>>,
    drops: &Rc<Cell<usize>>,
) -> (crate::Global<ManagedCell<TrackedNode>>, Vec<CellPtr>) {
    heap.scope(|heap, scope| {
        let first = heap.alloc_managed(scope, TrackedNode::new(0, traces, drops));
        let mut cur = first;
        let mut ptrs = vec![first.cell_ptr()];
        for i in 1..len {
            let next = heap.alloc_managed(scope, TrackedNode::new(i, traces, drops));
            {
                let no_gc = heap.no_gc();
                let cur_gc = cur.get(no_gc);
                cur_gc
                    .as_ref()
                    .value()
                    .next
                    .set(cur_gc, next.get(no_gc), heap);
            }
            cur = next;
            ptrs.push(cur.cell_ptr());
        }
        (heap.make_global(first.get(heap.no_gc())), ptrs)
    })
}

#[test]
fn sticky_promotion_prunes_old_graph_and_reclaims_young_garbage() {
    let old_traces = Rc::new(Cell::new(0usize));
    let young_traces = Rc::new(Cell::new(0usize));
    let old_drops = Rc::new(Cell::new(0usize));
    let young_drops = Rc::new(Cell::new(0usize));
    let mut heap = Heap::new();

    let (g_head, old_ptrs) = build_old_chain(&mut heap, 16, &old_traces, &old_drops);
    for &p in &old_ptrs {
        assert!(heap.is_young(p) && !heap.is_old(p));
    }
    heap.collect_minor_auto();
    assert!(heap.verify_auto().is_ok());
    for &p in &old_ptrs {
        assert!(heap.is_old(p) && !heap.is_young(p));
    }
    assert_eq!(old_drops.get(), 0);

    // Subsequent minor GCs must NOT re-trace any old node while reclaiming young garbage.
    for round in 0..5u64 {
        for i in 0..40u64 {
            let _ = heap.alloc_managed_raw(TrackedNode::new(
                1000 + round * 100 + i,
                &young_traces,
                &young_drops,
            ));
        }
        assert!(heap.stats().young_allocated_bytes > 0);
        let traces_before = old_traces.get();
        heap.collect_minor_auto();
        assert_eq!(old_traces.get() - traces_before, 0);
        assert!(heap.verify_auto().is_ok());
    }
    assert_eq!(young_drops.get(), 200);
    assert_eq!(old_drops.get(), 0);
    let stats = heap.stats();
    assert_eq!((stats.minor_collections, stats.full_collections), (6, 0));
    assert_eq!(stats.young_allocated_bytes, 0);
    assert_eq!(stats.old_live_bytes, stats.live_bytes);
    assert_eq!(
        stats.live_bytes + stats.reclaimed_bytes,
        stats.allocated_bytes
    );

    // Dropping roots leaves sticky old nodes untouched during minor GC until full GC runs.
    drop(g_head);
    heap.collect_minor_auto();
    assert_eq!(old_drops.get(), 0);
    for &p in &old_ptrs {
        assert!(heap.is_old(p));
    }
    heap.collect_full(&[]);
    assert!(heap.verify(&[]).is_ok());
    assert_eq!(old_drops.get(), 16);
    assert_eq!(heap.stats().full_collections, 1);
    assert_eq!(heap.stats().old_live_bytes, 0);
    assert_eq!(heap.stats().live_bytes, 0);
}

// ---------------------------------------------------------------------------
// 2. Write barrier fast paths, deduplication, and old->young subgraph survival
// ---------------------------------------------------------------------------

fn wire_old_to_young_subgraph(
    heap: &mut Heap,
    g_old: &crate::Global<ManagedCell<TrackedNode>>,
    traces: &Rc<Cell<usize>>,
    drops: &Rc<Cell<usize>>,
) -> [CellPtr; 3] {
    heap.scope(|heap, scope| {
        let first = heap.alloc_managed(scope, TrackedNode::new(10, traces, drops));
        let nested = heap.alloc_managed(scope, TrackedNode::new(11, traces, drops));
        let side = heap.alloc_managed(scope, TrackedNode::new(12, traces, drops));
        {
            let no_gc = heap.no_gc();
            let owner = g_old.get(no_gc);
            let first_gc = first.get(no_gc);
            // Young -> young must not log `first`.
            first_gc
                .as_ref()
                .value()
                .next
                .set(first_gc, nested.get(no_gc), heap);
            assert!(!heap.is_logged(first.cell_ptr()));
            assert_eq!(heap.remembered_len(), 0);

            // First old -> young write logs `owner` once; second deduplicates in remembered set.
            owner.as_ref().value().next.set(owner, first_gc, heap);
            assert!(heap.is_logged(g_old.cell_ptr()));
            assert_eq!(heap.remembered_len(), 1);
            owner
                .as_ref()
                .value()
                .extra
                .set(owner, side.get(no_gc).to_value(), heap);
            assert_eq!(heap.remembered_len(), 1);
        }
        [first.cell_ptr(), nested.cell_ptr(), side.cell_ptr()]
    })
}

#[test]
fn write_barrier_keeps_old_to_young_subgraph_and_deduplicates_owner() {
    let traces = Rc::new(Cell::new(0usize));
    let drops = Rc::new(Cell::new(0usize));
    let mut heap = Heap::new();
    heap.set_verify_on_gc(true);

    let (g_old, g_old_peer) = heap.scope(|heap, scope| {
        let a = heap.alloc_managed(scope, TrackedNode::new(1, &traces, &drops));
        let b = heap.alloc_managed(scope, TrackedNode::new(2, &traces, &drops));
        let no_gc = heap.no_gc();
        (
            heap.make_global(a.get(no_gc)),
            heap.make_global(b.get(no_gc)),
        )
    });
    heap.collect_minor_with_verify(&[]);
    assert!(heap.is_old(g_old.cell_ptr()) && heap.is_old(g_old_peer.cell_ptr()));
    assert_eq!(heap.remembered_len(), 0);

    // Writing scalars or old->old must stay on fast path without logging `g_old`.
    {
        let no_gc = heap.no_gc();
        let owner = g_old.get(no_gc);
        owner
            .as_ref()
            .value()
            .extra
            .set(owner, Value::from_i32(99), &heap);
        owner
            .as_ref()
            .value()
            .next
            .set(owner, g_old_peer.get(no_gc), &heap);
    }
    assert!(!heap.is_logged(g_old.cell_ptr()));
    assert_eq!(heap.remembered_len(), 0);

    let young_ptrs = wire_old_to_young_subgraph(&mut heap, &g_old, &traces, &drops);
    heap.collect_minor_with_verify(&[]);
    assert_eq!(heap.remembered_len(), 0);
    assert!(!heap.is_logged(g_old.cell_ptr()));
    assert_eq!(drops.get(), 0);
    for ptr in young_ptrs {
        assert!(heap.is_live(ptr) && heap.is_old(ptr));
    }

    let no_gc = heap.no_gc();
    let owner = g_old.get(no_gc).as_ref().value();
    let first = owner.next.get(no_gc).expect("young first kept");
    assert_eq!(first.as_ref().value().id, 10);
    assert_eq!(
        first
            .as_ref()
            .value()
            .next
            .get(no_gc)
            .map(|n| n.as_ref().value().id),
        Some(11)
    );
    assert_eq!(
        owner
            .extra
            .get(no_gc)
            .as_gc::<ManagedCell<TrackedNode>>(no_gc)
            .map(|c| c.as_ref().value().id),
        Some(12)
    );
}

// ---------------------------------------------------------------------------
// 3. Missing write barrier detection in `Heap::verify`
// ---------------------------------------------------------------------------

#[test]
fn verify_catches_missing_write_barrier_across_all_spaces() {
    let drops = Rc::new(Cell::new(0usize));
    let mut heap = Heap::new();

    let old_immix = alloc_raw_link(&mut heap, 1);
    let old_large = alloc_large_node(&mut heap, 2, &drops, None);
    let perm_owner = heap.alloc_perm(
        &RAW_LINK_SHAPE,
        RawLink {
            header: CellHeader::new(&RAW_LINK_SHAPE),
            _id: 3,
            next: Cell::new(None),
            alt: Cell::new(None),
        },
    );
    heap.collect_minor(&[old_immix, old_large]);
    assert!(heap.is_old(old_immix));
    assert!(heap.is_old(old_large));
    assert!(heap.is_old(perm_owner));

    let y1 = alloc_raw_link(&mut heap, 10);
    let y2 = alloc_raw_link(&mut heap, 11);
    let y3 = alloc_raw_link(&mut heap, 12);

    // Bypass write barriers on all three old owners.
    heap.cell_ref(old_immix)
        .expect("old_immix")
        .downcast_ref::<RawLink>(&RAW_LINK_SHAPE)
        .expect("RawLink")
        .next
        .set(Some(y1));
    heap.cell_ref(old_large)
        .expect("old_large")
        .downcast_ref::<LargeCellNode>(&LARGE_SHAPE)
        .expect("LargeCellNode")
        .child
        .set(Some(y2));
    heap.cell_ref(perm_owner)
        .expect("perm_owner")
        .downcast_ref::<RawLink>(&RAW_LINK_SHAPE)
        .expect("RawLink")
        .next
        .set(Some(y3));

    let errs = heap
        .verify(&[old_immix, old_large])
        .expect_err("unlogged old->young edges must fail verification");
    assert!(errs.contains(&VerifyError::MissingWriteBarrier {
        owner: old_immix,
        target: y1,
    }));
    assert!(errs.contains(&VerifyError::MissingWriteBarrier {
        owner: old_large,
        target: y2,
    }));
    assert!(errs.contains(&VerifyError::MissingWriteBarrier {
        owner: perm_owner,
        target: y3,
    }));

    // Issuing the missing write barriers restores heap validity and saves all three young targets.
    heap.write_barrier(old_immix, raw_object_value(y1));
    heap.write_barrier(old_large, raw_object_value(y2));
    heap.write_barrier(perm_owner, raw_object_value(y3));
    assert_eq!(heap.remembered_len(), 3);
    assert!(heap.verify(&[old_immix, old_large]).is_ok());

    heap.collect_minor(&[old_immix, old_large]);
    assert!(heap.verify(&[old_immix, old_large]).is_ok());
    for y in [y1, y2, y3] {
        assert!(heap.is_old(y));
    }
}

// ---------------------------------------------------------------------------
// 4. Old weak containers (WeakMember, HeapWeakMap, FinalizationToken) + young
// ---------------------------------------------------------------------------

struct OldWeakFixture {
    map: crate::Global<ManagedCell<HeapWeakMap>>,
    weak_live: crate::Global<ManagedCell<WeakOnlyNode>>,
    weak_dead: crate::Global<ManagedCell<WeakOnlyNode>>,
    old_key: crate::Global<ManagedCell<TrackedNode>>,
}

fn setup_old_weak_fixture(
    heap: &mut Heap,
    traces: &Rc<Cell<usize>>,
    drops: &Rc<Cell<usize>>,
) -> OldWeakFixture {
    let fixture = heap.scope(|heap, scope| {
        let map = heap.alloc_managed(scope, HeapWeakMap::new());
        let wl = heap.alloc_managed(
            scope,
            WeakOnlyNode {
                weak: WeakMember::empty(),
            },
        );
        let wd = heap.alloc_managed(
            scope,
            WeakOnlyNode {
                weak: WeakMember::empty(),
            },
        );
        let ok = heap.alloc_managed(scope, TrackedNode::new(1, traces, drops));
        let no_gc = heap.no_gc();
        OldWeakFixture {
            map: heap.make_global(map.get(no_gc)),
            weak_live: heap.make_global(wl.get(no_gc)),
            weak_dead: heap.make_global(wd.get(no_gc)),
            old_key: heap.make_global(ok.get(no_gc)),
        }
    });
    heap.register_finalization(fixture.old_key.cell_ptr(), FinalizationToken(100));
    heap.collect_minor_auto();
    assert!(heap.is_old(fixture.map.cell_ptr()));
    assert!(heap.is_old(fixture.weak_live.cell_ptr()));
    assert!(heap.is_old(fixture.weak_dead.cell_ptr()));
    assert!(heap.is_old(fixture.old_key.cell_ptr()));
    fixture
}

fn populate_old_weak_fixture(
    heap: &mut Heap,
    f: &OldWeakFixture,
    traces: &Rc<Cell<usize>>,
    drops: &Rc<Cell<usize>>,
) -> (crate::Global<ManagedCell<TrackedNode>>, [CellPtr; 7]) {
    heap.scope(|heap, scope| {
        let y_from_old = heap.alloc_managed(scope, TrackedNode::new(10, traces, drops));
        let y_k1 = heap.alloc_managed(scope, TrackedNode::new(11, traces, drops));
        let y_k2 = heap.alloc_managed(scope, TrackedNode::new(12, traces, drops));
        let y_leaf = heap.alloc_managed(scope, TrackedNode::new(13, traces, drops));
        let y_dead_k = heap.alloc_managed(scope, TrackedNode::new(14, traces, drops));
        let y_dead_v = heap.alloc_managed(scope, TrackedNode::new(15, traces, drops));
        let y_weak_dead = heap.alloc_managed(scope, TrackedNode::new(16, traces, drops));
        {
            let no_gc = heap.no_gc();
            let wm = f.map.get(no_gc).as_ref().value();
            wm.insert(y_k2.cell_ptr(), y_leaf.get(no_gc).to_raw_value());
            wm.insert(y_k1.cell_ptr(), y_k2.get(no_gc).to_raw_value());
            wm.insert(f.old_key.cell_ptr(), y_from_old.get(no_gc).to_raw_value());
            wm.insert(y_dead_k.cell_ptr(), y_dead_v.get(no_gc).to_raw_value());
            f.weak_live
                .get(no_gc)
                .as_ref()
                .value()
                .weak
                .set(Some(y_k1.get(no_gc)));
            f.weak_dead
                .get(no_gc)
                .as_ref()
                .value()
                .weak
                .set(Some(y_weak_dead.get(no_gc)));
        }
        heap.register_finalization(y_k1.cell_ptr(), FinalizationToken(200));
        heap.register_finalization(y_dead_k.cell_ptr(), FinalizationToken(201));
        heap.register_finalization(y_weak_dead.cell_ptr(), FinalizationToken(202));
        (
            heap.make_global(y_k1.get(heap.no_gc())),
            [
                y_from_old.cell_ptr(),
                y_k1.cell_ptr(),
                y_k2.cell_ptr(),
                y_leaf.cell_ptr(),
                y_dead_k.cell_ptr(),
                y_dead_v.cell_ptr(),
                y_weak_dead.cell_ptr(),
            ],
        )
    })
}

#[test]
fn old_weak_containers_and_finalization_handle_young_targets_in_minor_gc() {
    let traces = Rc::new(Cell::new(0usize));
    let drops = Rc::new(Cell::new(0usize));
    let mut heap = Heap::new();
    let f = setup_old_weak_fixture(&mut heap, &traces, &drops);
    let (g_k1, ptrs) = populate_old_weak_fixture(&mut heap, &f, &traces, &drops);

    heap.collect_minor_auto();
    assert!(heap.verify_auto().is_ok());
    for live in &ptrs[0..4] {
        assert!(heap.is_old(*live));
    }
    for dead in &ptrs[4..7] {
        assert!(!heap.is_live(*dead));
    }
    assert_eq!(drops.get(), 3);
    let mut cleanups: Vec<u64> = heap
        .take_pending_cleanups()
        .into_iter()
        .map(|t| t.0)
        .collect();
    cleanups.sort_unstable();
    assert_eq!(cleanups, vec![201, 202]);

    let no_gc = heap.no_gc();
    let wm = f.map.get(no_gc).as_ref().value();
    assert_eq!(wm.len(), 3);
    assert!(wm.contains_key(f.old_key.cell_ptr()) && wm.contains_key(g_k1.cell_ptr()));
    assert!(wm.contains_key(ptrs[2]) && !wm.contains_key(ptrs[4]));
    assert_eq!(
        f.weak_live
            .get(no_gc)
            .as_ref()
            .value()
            .weak
            .get(no_gc)
            .map(|g| g.as_ref().value().id),
        Some(11)
    );
    assert!(f.weak_dead.get(no_gc).as_ref().value().weak.is_empty());
}

// ---------------------------------------------------------------------------
// 5. LargeSpace, PermSpace, and cross-line cells across minor/full boundaries
// ---------------------------------------------------------------------------

fn set_raw_link_next(heap: &Heap, owner: CellPtr, target: Option<CellPtr>) {
    heap.cell_ref(owner)
        .expect("owner")
        .downcast_ref::<RawLink>(&RAW_LINK_SHAPE)
        .expect("RawLink")
        .next
        .set(target);
    if let Some(t) = target {
        heap.write_barrier(owner, raw_object_value(t));
    }
}

#[test]
fn large_perm_and_cross_line_cells_survive_and_reclaim_in_minor_gc() {
    let drops = Rc::new(Cell::new(0usize));
    let mut heap = Heap::new();

    let old_large = alloc_large_node(&mut heap, 1, &drops, None);
    let old_immix = alloc_raw_link(&mut heap, 2);
    let perm_root = heap.alloc_perm(
        &RAW_LINK_SHAPE,
        RawLink {
            header: CellHeader::new(&RAW_LINK_SHAPE),
            _id: 3,
            next: Cell::new(None),
            alt: Cell::new(None),
        },
    );
    let old_med = heap.alloc_fixed(
        &MEDIUM_SHAPE,
        MediumCell {
            header: CellHeader::new(&MEDIUM_SHAPE),
            tag: 77,
            payload: [0xCC; 600],
        },
    );
    assert!(size_of::<MediumCell>() > 2 * LINE_SIZE);
    heap.collect_minor(&[old_large, old_immix, old_med]);
    assert!(heap.is_old(old_large) && heap.is_old(old_immix) && heap.is_old(old_med));

    let young_from_large = alloc_raw_link(&mut heap, 10);
    let young_large_kept = alloc_large_node(&mut heap, 11, &drops, None);
    let young_large_dead = alloc_large_node(&mut heap, 12, &drops, None);
    let young_from_perm = alloc_raw_link(&mut heap, 13);
    let _dead_med = heap.alloc_fixed(
        &MEDIUM_SHAPE,
        MediumCell {
            header: CellHeader::new(&MEDIUM_SHAPE),
            tag: 88,
            payload: [0xDD; 600],
        },
    );
    let tail_young_kept = alloc_raw_link(&mut heap, 14);
    assert_eq!(heap.space_of(young_large_kept), Some(CellSpace::Large));
    assert!(heap.is_young(young_large_kept) && heap.is_young(young_large_dead));

    heap.cell_ref(old_large)
        .expect("old_large")
        .downcast_ref::<LargeCellNode>(&LARGE_SHAPE)
        .expect("LargeCellNode")
        .child
        .set(Some(young_from_large));
    heap.write_barrier(old_large, raw_object_value(young_from_large));
    set_raw_link_next(&heap, old_immix, Some(young_large_kept));
    set_raw_link_next(&heap, perm_root, Some(young_from_perm));

    let roots = [old_large, old_immix, old_med, tail_young_kept];
    assert!(heap.verify(&roots).is_ok());
    heap.collect_minor(&roots);
    assert!(heap.verify(&roots).is_ok());
    assert!(heap.is_old(young_from_large) && heap.is_old(young_large_kept));
    assert!(heap.is_old(young_from_perm) && heap.is_old(tail_young_kept));
    assert!(!heap.is_live(young_large_dead));
    assert_eq!((drops.get(), heap.stats().large_objects), (1, 2));

    heap.collect_full(&roots);
    assert!(heap.verify(&roots).is_ok());
    assert!(heap.is_old(young_from_perm));
    let med = heap
        .cell_ref(old_med)
        .expect("old_med live")
        .downcast_ref::<MediumCell>(&MEDIUM_SHAPE)
        .expect("MediumCell");
    assert_eq!(med.tag, 77);
    assert!(med.payload.iter().all(|&b| b == 0xCC));

    set_raw_link_next(&heap, perm_root, None);
    heap.collect_full(&[]);
    assert!(heap.verify(&[]).is_ok());
    assert!(!heap.is_live(young_from_perm) && heap.is_live(perm_root));
    assert_eq!(drops.get(), 3);
}

// ---------------------------------------------------------------------------
// 6. Adaptive young budget & collect_recommended switching Minor -> Full
// ---------------------------------------------------------------------------

#[test]
fn recommended_collection_and_adaptive_young_budget() {
    let mut heap = Heap::with_config(HeapConfig {
        gc_threshold_bytes: 512,
        max_pooled_blocks: 4,
        growth_factor_percent: 200,
    });
    assert_eq!(heap.young_budget(), 512);
    assert!(!heap.should_collect_minor());
    assert!(!heap.should_collect_full());
    assert!(!heap.should_collect());

    // Low survival rate (0%): triggers minor GC and grows young_budget.
    for i in 0..32u64 {
        let _ = alloc_raw_link(&mut heap, i);
    }
    assert!(heap.should_collect_minor());
    assert!(!heap.should_collect_full());
    assert_eq!(heap.collect_recommended(&[]), GcKind::Minor);
    assert!(heap.young_budget() > 512);
    assert_eq!(heap.stats().minor_collections, 1);
    assert_eq!(heap.stats().full_collections, 0);

    // High survival rate (100%): shrinks young_budget and eventually triggers Full GC.
    let mut survivors = Vec::new();
    for i in 0..40u64 {
        survivors.push(alloc_raw_link(&mut heap, 100 + i));
    }
    let budget_before = heap.young_budget();
    assert_eq!(heap.collect_recommended(&survivors), GcKind::Minor);
    assert!(heap.young_budget() < budget_before);
    assert!(heap.should_collect_full());
    assert_eq!(heap.collect_recommended(&survivors), GcKind::Full);
    assert_eq!(heap.stats().full_collections, 1);
    assert!(!heap.should_collect_full());
    assert!(heap.verify(&survivors).is_ok());
}

// ---------------------------------------------------------------------------
// 7. 3,000-step randomized mixed minor + full + weak + ephemeron + finalizer oracle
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
enum GenNodeKind {
    Link,
    Medium,
    Large,
    Weak,
    Ephemeron,
    WeakMap,
    Finalizable,
    Perm,
}

struct ModelNode {
    ptr: CellPtr,
    pin: Option<crate::PinGuard>,
    kind: GenNodeKind,
    strong: Vec<Option<usize>>,
    weak: Option<usize>,
    ephemerons: [(Option<usize>, Option<usize>); EPH_CAP],
    weak_map: HashMap<usize, usize>,
    alive: bool,
    old: bool,
}

struct GenOracle {
    heap: Heap,
    nodes: Vec<ModelNode>,
    live_ids: Vec<usize>,
    roots: Vec<usize>,
    fin_regs: Vec<(usize, u64)>,
    next_token: u64,
    finalized_ids: Rc<RefCell<Vec<u64>>>,
    finalized_count: Rc<Cell<usize>>,
    rng: Rng,
}

impl GenOracle {
    fn new(seed: u64) -> Self {
        Self {
            heap: Heap::with_config(HeapConfig {
                gc_threshold_bytes: 16 * 1024,
                max_pooled_blocks: 8,
                growth_factor_percent: 200,
            }),
            nodes: Vec::new(),
            live_ids: Vec::new(),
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

    fn spawn(&mut self) {
        let id = self.nodes.len();
        let roll = self.rng.range(100);
        let (ptr, kind, slots, old) = self.alloc_node_by_roll(id, roll);
        let pin = Some(self.heap.pin_cell(ptr));
        self.nodes.push(ModelNode {
            ptr,
            pin,
            kind,
            strong: vec![None; slots],
            weak: None,
            ephemerons: [(None, None); EPH_CAP],
            weak_map: HashMap::new(),
            alive: true,
            old,
        });
        self.live_ids.push(id);
        if self.rng.range(5) == 0 && self.roots.len() < 28 {
            self.roots.push(id);
        }
        if !old && self.rng.range(8) == 0 {
            let tok = self.next_token;
            self.next_token += 1;
            self.heap.register_finalization(ptr, FinalizationToken(tok));
            self.fin_regs.push((id, tok));
        }
    }

    fn alloc_node_by_roll(
        &mut self,
        id: usize,
        roll: usize,
    ) -> (CellPtr, GenNodeKind, usize, bool) {
        if roll < 38 {
            (
                alloc_raw_link(&mut self.heap, id as u64),
                GenNodeKind::Link,
                2,
                false,
            )
        } else if roll < 48 {
            let p = self.heap.alloc_fixed(
                &MEDIUM_SHAPE,
                MediumCell {
                    header: CellHeader::new(&MEDIUM_SHAPE),
                    tag: id as u64,
                    payload: [u8::try_from(id % 251).expect("u8"); 600],
                },
            );
            (p, GenNodeKind::Medium, 0, false)
        } else if roll < 60 {
            let p = self.heap.alloc_fixed(
                &WEAK_BOX_SHAPE,
                WeakBox {
                    header: CellHeader::new(&WEAK_BOX_SHAPE),
                    weak: WeakSlot::new(None),
                },
            );
            (p, GenNodeKind::Weak, 0, false)
        } else if roll < 72 {
            let p = self.heap.alloc_fixed(
                &EPH_SHAPE,
                EphTable {
                    header: CellHeader::new(&EPH_SHAPE),
                    keys: [const { WeakSlot::new(None) }; EPH_CAP],
                    vals: [const { WeakSlot::new(None) }; EPH_CAP],
                },
            );
            (p, GenNodeKind::Ephemeron, 0, false)
        } else if roll < 82 {
            let p = self.heap.alloc_managed_raw(HeapWeakMap::new());
            (p, GenNodeKind::WeakMap, 0, false)
        } else if roll < 91 {
            let p = self.heap.alloc_fixed(
                &FIN_SHAPE,
                FinNode {
                    header: CellHeader::new(&FIN_SHAPE),
                    guard: Cell::new(Some(DropCounter {
                        count: Rc::clone(&self.finalized_count),
                        log: Some((Rc::clone(&self.finalized_ids), id as u64)),
                    })),
                },
            );
            (p, GenNodeKind::Finalizable, 0, false)
        } else if roll < 96 {
            let p = alloc_large_node(
                &mut self.heap,
                id as u64,
                &self.finalized_count,
                Some(&self.finalized_ids),
            );
            (p, GenNodeKind::Large, 1, false)
        } else {
            let p = self.heap.alloc_perm(
                &RAW_LINK_SHAPE,
                RawLink {
                    header: CellHeader::new(&RAW_LINK_SHAPE),
                    _id: id as u64,
                    next: Cell::new(None),
                    alt: Cell::new(None),
                },
            );
            (p, GenNodeKind::Perm, 2, true)
        }
    }

    fn mutate_edge(&mut self) {
        let Some(src) = self.pick_live() else {
            return;
        };
        let target = (self.rng.range(5) != 0).then(|| self.pick_live()).flatten();
        let target_ptr = target.map(|t| self.nodes[t].ptr);
        let src_ptr = self.nodes[src].ptr;

        match self.nodes[src].kind {
            GenNodeKind::Link | GenNodeKind::Perm => {
                let slot = self.rng.range(2);
                self.nodes[src].strong[slot] = target;
                let node = self
                    .heap
                    .cell_ref(src_ptr)
                    .expect("live")
                    .downcast_ref::<RawLink>(&RAW_LINK_SHAPE)
                    .expect("RawLink");
                if slot == 0 {
                    node.next.set(target_ptr);
                } else {
                    node.alt.set(target_ptr);
                }
                if let Some(tp) = target_ptr {
                    self.heap.write_barrier(src_ptr, raw_object_value(tp));
                }
            }
            GenNodeKind::Large => {
                self.nodes[src].strong[0] = target;
                self.heap
                    .cell_ref(src_ptr)
                    .expect("live")
                    .downcast_ref::<LargeCellNode>(&LARGE_SHAPE)
                    .expect("LargeCellNode")
                    .child
                    .set(target_ptr);
                if let Some(tp) = target_ptr {
                    self.heap.write_barrier(src_ptr, raw_object_value(tp));
                }
            }
            GenNodeKind::Weak => {
                self.nodes[src].weak = target;
                self.heap
                    .cell_ref(src_ptr)
                    .expect("live")
                    .downcast_ref::<WeakBox>(&WEAK_BOX_SHAPE)
                    .expect("WeakBox")
                    .weak
                    .set(target_ptr);
            }
            GenNodeKind::Ephemeron => self.mutate_ephemeron_edge(src, target, target_ptr),
            GenNodeKind::WeakMap => self.mutate_weak_map_edge(src, target, target_ptr),
            GenNodeKind::Medium | GenNodeKind::Finalizable => {}
        }
    }

    fn mutate_ephemeron_edge(&mut self, src: usize, key: Option<usize>, key_ptr: Option<CellPtr>) {
        let slot = self.rng.range(EPH_CAP);
        let val = key.and_then(|_| self.pick_live());
        let val_ptr = val.map(|v| self.nodes[v].ptr);
        self.nodes[src].ephemerons[slot] = (key, val);
        let table = self
            .heap
            .cell_ref(self.nodes[src].ptr)
            .expect("live")
            .downcast_ref::<EphTable>(&EPH_SHAPE)
            .expect("EphTable");
        table.keys[slot].set(key_ptr);
        table.vals[slot].set(val_ptr);
    }

    fn mutate_weak_map_edge(&mut self, src: usize, key: Option<usize>, key_ptr: Option<CellPtr>) {
        let Some(k) = key else {
            return;
        };
        let Some(val) = self.pick_live() else {
            return;
        };
        let val_ptr = self.nodes[val].ptr;
        self.nodes[src].weak_map.insert(k, val);
        let map = self
            .heap
            .cell_ref(self.nodes[src].ptr)
            .expect("live")
            .downcast_ref::<ManagedCell<HeapWeakMap>>(crate::managed_shape::<HeapWeakMap>())
            .expect("ManagedCell<HeapWeakMap>");
        let _ = map
            .value()
            .insert(key_ptr.expect("key_ptr"), raw_object_value(val_ptr));
    }

    fn mutate_roots(&mut self) {
        if self.roots.len() > 2 && self.rng.range(2) == 0 {
            let idx = self.rng.range(self.roots.len());
            self.roots.swap_remove(idx);
        } else if let Some(id) = self.pick_live()
            && self.roots.len() < 32
        {
            self.roots.push(id);
        }
    }

    fn compute_expected_live(&self, kind: GcKind) -> HashSet<usize> {
        let mut reachable = HashSet::new();
        let mut queue = VecDeque::new();
        for (id, node) in self.nodes.iter().enumerate() {
            let seed = match kind {
                GcKind::Minor => node.alive && node.old,
                GcKind::Full => node.alive && node.kind == GenNodeKind::Perm,
            };
            if seed && reachable.insert(id) {
                queue.push_back(id);
            }
        }
        for &r in &self.roots {
            if self.nodes[r].alive && reachable.insert(r) {
                queue.push_back(r);
            }
        }
        self.expand_reachable(&mut reachable, &mut queue);
        reachable
    }

    fn expand_reachable(&self, reachable: &mut HashSet<usize>, queue: &mut VecDeque<usize>) {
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
                if !reachable.contains(&id) {
                    continue;
                }
                match node.kind {
                    GenNodeKind::Ephemeron => {
                        for (k, v) in node.ephemerons {
                            if let (Some(k_id), Some(v_id)) = (k, v)
                                && reachable.contains(&k_id)
                                && self.nodes[v_id].alive
                                && reachable.insert(v_id)
                            {
                                queue.push_back(v_id);
                                added = true;
                            }
                        }
                    }
                    GenNodeKind::WeakMap => {
                        for (&k_id, &v_id) in &node.weak_map {
                            if reachable.contains(&k_id)
                                && self.nodes[v_id].alive
                                && reachable.insert(v_id)
                            {
                                queue.push_back(v_id);
                                added = true;
                            }
                        }
                    }
                    GenNodeKind::Link
                    | GenNodeKind::Medium
                    | GenNodeKind::Large
                    | GenNodeKind::Weak
                    | GenNodeKind::Finalizable
                    | GenNodeKind::Perm => {}
                }
            }
            if !added {
                break;
            }
        }
    }

    fn collect_and_check(&mut self, kind: GcKind) {
        let root_ptrs: Vec<CellPtr> = self.roots.iter().map(|&r| self.nodes[r].ptr).collect();
        assert!(self.heap.verify(&root_ptrs).is_ok());

        let expected = self.compute_expected_live(kind);
        let prev_fin: HashSet<u64> = self.finalized_ids.borrow().iter().copied().collect();
        match kind {
            GcKind::Minor => self.heap.collect_minor(&root_ptrs),
            GcKind::Full => self.heap.collect_full(&root_ptrs),
        }
        assert!(self.heap.verify(&root_ptrs).is_ok());
        assert_eq!(self.heap.remembered_len(), 0);

        self.check_post_gc_state(&expected, &prev_fin);
    }

    fn check_post_gc_state(&mut self, expected: &HashSet<usize>, prev_fin: &HashSet<u64>) {
        let new_fin: HashSet<u64> = self.finalized_ids.borrow().iter().copied().collect();
        let node_addrs: Vec<usize> = self.nodes.iter().map(|n| n.ptr.addr()).collect();
        let mut next_live = Vec::new();
        let mut newly_dead_fin = HashSet::new();

        for (id, node) in self.nodes.iter_mut().enumerate() {
            if !node.alive {
                continue;
            }
            let should_live = expected.contains(&id);
            assert_eq!(self.heap.is_live(node.ptr), should_live, "node {id}");
            if should_live {
                node.old = true;
                assert!(self.heap.is_old(node.ptr), "survivor {id} must be old");
                next_live.push(id);
                verify_weak_node(&self.heap, node, expected, &node_addrs);
            } else {
                node.alive = false;
                node.old = false;
                node.pin = None;
                if matches!(node.kind, GenNodeKind::Finalizable | GenNodeKind::Large) {
                    newly_dead_fin.insert(id as u64);
                }
            }
        }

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
        assert_eq!(actual_tokens, expected_tokens, "cleanup token mismatch");

        self.live_ids = next_live;
        self.roots.retain(|&r| self.nodes[r].alive);
        let s = self.heap.stats();
        assert_eq!(s.live_bytes + s.reclaimed_bytes, s.allocated_bytes);
        assert_eq!(
            s.old_live_bytes + s.young_allocated_bytes + s.perm_bytes,
            s.live_bytes
        );
        assert_eq!(s.collections, s.minor_collections + s.full_collections);
    }

    fn clear_perm_edges(&mut self) {
        for node in &mut self.nodes {
            if node.kind == GenNodeKind::Perm {
                node.strong.fill(None);
                let link = self
                    .heap
                    .cell_ref(node.ptr)
                    .expect("perm live")
                    .downcast_ref::<RawLink>(&RAW_LINK_SHAPE)
                    .expect("RawLink");
                link.next.set(None);
                link.alt.set(None);
            }
        }
    }
}

fn verify_weak_node(
    heap: &Heap,
    node: &mut ModelNode,
    expected: &HashSet<usize>,
    node_addrs: &[usize],
) {
    match node.kind {
        GenNodeKind::Weak => {
            if node.weak.is_some_and(|t| !expected.contains(&t)) {
                node.weak = None;
            }
            let actual = heap
                .cell_ref(node.ptr)
                .expect("live weak")
                .downcast_ref::<WeakBox>(&WEAK_BOX_SHAPE)
                .expect("WeakBox")
                .weak
                .get();
            assert_eq!(actual.map(CellPtr::addr), node.weak.map(|t| node_addrs[t]));
        }
        GenNodeKind::Ephemeron => {
            let table = heap
                .cell_ref(node.ptr)
                .expect("live eph")
                .downcast_ref::<EphTable>(&EPH_SHAPE)
                .expect("EphTable");
            for slot in 0..EPH_CAP {
                if node.ephemerons[slot]
                    .0
                    .is_some_and(|k| !expected.contains(&k))
                {
                    node.ephemerons[slot] = (None, None);
                }
                assert_eq!(
                    table.keys[slot].get().map(CellPtr::addr),
                    node.ephemerons[slot].0.map(|k| node_addrs[k]),
                );
                assert_eq!(
                    table.vals[slot].get().map(CellPtr::addr),
                    node.ephemerons[slot].1.map(|v| node_addrs[v]),
                );
            }
        }
        GenNodeKind::WeakMap => {
            node.weak_map.retain(|k, _| expected.contains(k));
            let map = heap
                .cell_ref(node.ptr)
                .expect("live map")
                .downcast_ref::<ManagedCell<HeapWeakMap>>(crate::managed_shape::<HeapWeakMap>())
                .expect("ManagedCell<HeapWeakMap>")
                .value();
            assert_eq!(map.len(), node.weak_map.len());
            for (&k, &v) in &node.weak_map {
                let k_ptr = CellPtr::from_addr(node_addrs[k]).expect("valid addr");
                let v_ptr = CellPtr::from_addr(node_addrs[v]).expect("valid addr");
                assert_eq!(map.get(k_ptr), Some(raw_object_value(v_ptr)));
            }
        }
        GenNodeKind::Link
        | GenNodeKind::Medium
        | GenNodeKind::Large
        | GenNodeKind::Finalizable
        | GenNodeKind::Perm => {}
    }
}

#[test]
fn randomized_generational_oracle_3000_steps() {
    let mut oracle = GenOracle::new(0x5EED_CAFE_1234_ABCDu64);
    for step in 1..=3_000usize {
        match oracle.rng.range(10) {
            0..=3 => oracle.spawn(),
            4..=7 => oracle.mutate_edge(),
            8..=9 => oracle.mutate_roots(),
            _ => unreachable!("range(10) yields 0..10"),
        }
        if step % 100 == 0 {
            oracle.collect_and_check(GcKind::Full);
        } else if step % 20 == 0 {
            oracle.collect_and_check(GcKind::Minor);
        }
    }
    assert!(oracle.heap.stats().minor_collections >= 120);
    assert!(oracle.heap.stats().full_collections >= 30);

    // Clear all roots and perm edges: final full GC must reclaim every non-perm node.
    oracle.roots.clear();
    oracle.clear_perm_edges();
    oracle.collect_and_check(GcKind::Full);

    let expected_fin_total = oracle
        .nodes
        .iter()
        .filter(|n| matches!(n.kind, GenNodeKind::Finalizable | GenNodeKind::Large))
        .count();
    let perm_count = oracle
        .nodes
        .iter()
        .filter(|n| n.kind == GenNodeKind::Perm)
        .count();
    assert_eq!(oracle.live_ids.len(), perm_count);
    assert_eq!(oracle.finalized_count.get(), expected_fin_total);

    let final_ids = Rc::clone(&oracle.finalized_ids);
    let final_cnt = Rc::clone(&oracle.finalized_count);
    drop(oracle);
    assert_eq!(Rc::strong_count(&final_cnt), 1);
    assert_eq!(Rc::strong_count(&final_ids), 1);
    let mut seen = HashMap::<u64, usize>::new();
    for &id in final_ids.borrow().iter() {
        *seen.entry(id).or_default() += 1;
    }
    assert!(seen.values().all(|&c| c == 1));
}

#[test]
fn external_memory_pressure_triggers_full_gc_and_resets_threshold() {
    let mut heap = Heap::new();
    assert!(!heap.should_collect_full());

    crate::record_external_alloc(crate::DEFAULT_EXTERNAL_GC_THRESHOLD_BYTES - 1);
    assert!(!heap.should_collect_full());

    crate::record_external_alloc(1);
    assert!(heap.should_collect_full());
    assert!(heap.should_collect());
    assert_eq!(heap.collect_recommended(&[]), GcKind::Full);
    assert!(!heap.should_collect_full());

    crate::record_external_free(crate::DEFAULT_EXTERNAL_GC_THRESHOLD_BYTES);
    assert!(!heap.should_collect_full());
}
