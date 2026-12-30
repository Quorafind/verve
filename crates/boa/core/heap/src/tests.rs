//! Comprehensive unit tests and randomized differential graph oracle for `boa_heap`.

#![forbid(unsafe_code)]
#![allow(clippy::large_stack_arrays)]

use core::cell::Cell;
use core::mem::size_of;
use std::collections::{HashMap, HashSet, VecDeque};
use std::rc::Rc;

use crate::{
    BLOCK_MASK, BLOCK_SIZE, CellHeader, CellKind, CellPtr, CellRef, CellShape, CellSpace,
    FinalizationToken, Heap, HeapConfig, IMMIX_HEADER_BYTES, LARGE_THRESHOLD, LINE_SIZE, RawValue,
    SizeRule, VerifyError, Visitor, WeakSlot, untyped_cell_type_id,
};

// ---------------------------------------------------------------------------
// Test cell definitions (zero unsafe, interior mutability via `Cell`/`WeakSlot`)
// ---------------------------------------------------------------------------

#[repr(C)]
struct LinkNode {
    header: CellHeader,
    id: u64,
    next: Cell<Option<CellPtr>>,
    alt: Cell<Option<CellPtr>>,
}

static LINK_KIND: CellKind = CellKind {
    name: "LinkNode",
    size: SizeRule::Fixed(size_of::<LinkNode>()),
    trace: trace_link_node,
    finalize: None,
    type_id: untyped_cell_type_id,
};
static LINK_SHAPE: CellShape = CellShape { kind: &LINK_KIND };

fn trace_link_node(cell: CellRef<'_>, visitor: &mut Visitor) {
    let node = cell
        .downcast_ref::<LinkNode>(&LINK_SHAPE)
        .expect("LinkNode");
    if let Some(next) = node.next.get() {
        visitor.visit_cell(next);
    }
    if let Some(alt) = node.alt.get() {
        visitor.visit_cell(alt);
    }
}

#[repr(C)]
struct MediumCell {
    header: CellHeader,
    tag: u64,
    payload: [u8; 600],
}

static MEDIUM_KIND: CellKind = CellKind {
    name: "MediumCell",
    size: SizeRule::Fixed(size_of::<MediumCell>()),
    trace: |_, _| {},
    finalize: None,
    type_id: untyped_cell_type_id,
};
static MEDIUM_SHAPE: CellShape = CellShape { kind: &MEDIUM_KIND };

#[repr(C)]
struct LargeNode {
    header: CellHeader,
    id: u64,
    child: Cell<Option<CellPtr>>,
    guard: Cell<Option<DropGuard>>,
    payload: [u8; LARGE_THRESHOLD + 64],
}

static LARGE_KIND: CellKind = CellKind {
    name: "LargeNode",
    size: SizeRule::Fixed(size_of::<LargeNode>()),
    trace: trace_large_node,
    finalize: Some(finalize_large_node),
    type_id: untyped_cell_type_id,
};
static LARGE_SHAPE: CellShape = CellShape { kind: &LARGE_KIND };

fn trace_large_node(cell: CellRef<'_>, visitor: &mut Visitor) {
    let node = cell
        .downcast_ref::<LargeNode>(&LARGE_SHAPE)
        .expect("LargeNode");
    if let Some(child) = node.child.get() {
        visitor.visit_cell(child);
    }
}

fn finalize_large_node(cell: CellRef<'_>) {
    let node = cell
        .downcast_ref::<LargeNode>(&LARGE_SHAPE)
        .expect("LargeNode");
    drop(node.guard.take());
}

/// Dynamic cell storing `[len_and_id: u64, slot_0: RawValue, ..., slot_{len-1}: RawValue]`.
static DYN_ARRAY_KIND: CellKind = CellKind {
    name: "DynArray",
    size: SizeRule::Dynamic(dyn_array_size),
    trace: trace_dyn_array,
    finalize: None,
    type_id: untyped_cell_type_id,
};
static DYN_ARRAY_SHAPE: CellShape = CellShape {
    kind: &DYN_ARRAY_KIND,
};

fn dyn_array_size(cell: CellRef<'_>) -> usize {
    let word = cell.read_dynamic_len_word();
    let len = usize::try_from(word & 0xFFFF_FFFF).expect("u32 fits in usize");
    size_of::<CellHeader>() + (1 + len) * size_of::<RawValue>()
}

fn trace_dyn_array(cell: CellRef<'_>, visitor: &mut Visitor) {
    let slots = cell.payload_values();
    for slot in &slots[1..] {
        visitor.visit_raw_value(slot.get());
    }
}

fn alloc_dyn_array(heap: &mut Heap, id: u32, len: usize) -> CellPtr {
    let total = size_of::<CellHeader>() + (1 + len) * size_of::<RawValue>();
    let header_word = (u64::from(id) << 32) | u64::try_from(len).expect("len fits in u32");
    heap.alloc_dynamic(&DYN_ARRAY_SHAPE, total, |payload| {
        payload[..8].copy_from_slice(&header_word.to_ne_bytes());
        for chunk in payload[8..].chunks_exact_mut(8) {
            chunk.copy_from_slice(&RawValue::NULL.to_bits().to_ne_bytes());
        }
    })
}

#[repr(C)]
struct WeakBox {
    header: CellHeader,
    id: u64,
    weak: WeakSlot,
}

static WEAK_BOX_KIND: CellKind = CellKind {
    name: "WeakBox",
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
        .expect("WeakBox");
    visitor.visit_weak_slot(cell.weak_slot_ref(&wb.weak));
}

const EPHEMERON_CAP: usize = 4;

#[repr(C)]
struct EphemeronTable {
    header: CellHeader,
    id: u64,
    keys: [WeakSlot; EPHEMERON_CAP],
    vals: [WeakSlot; EPHEMERON_CAP],
}

static EPHEMERON_KIND: CellKind = CellKind {
    name: "EphemeronTable",
    size: SizeRule::Fixed(size_of::<EphemeronTable>()),
    trace: trace_ephemeron_table,
    finalize: None,
    type_id: untyped_cell_type_id,
};
static EPHEMERON_SHAPE: CellShape = CellShape {
    kind: &EPHEMERON_KIND,
};

fn trace_ephemeron_table(cell: CellRef<'_>, visitor: &mut Visitor) {
    let table = cell
        .downcast_ref::<EphemeronTable>(&EPHEMERON_SHAPE)
        .expect("EphemeronTable");
    for idx in 0..EPHEMERON_CAP {
        visitor.visit_ephemeron_slots(
            cell.weak_slot_ref(&table.keys[idx]),
            cell.weak_slot_ref(&table.vals[idx]),
        );
    }
}

struct DropGuard {
    counter: Rc<Cell<usize>>,
    log: Option<(Rc<core::cell::RefCell<Vec<u64>>>, u64)>,
}

impl Drop for DropGuard {
    fn drop(&mut self) {
        self.counter.set(self.counter.get() + 1);
        if let Some((log, id)) = &self.log {
            log.borrow_mut().push(*id);
        }
    }
}

#[repr(C)]
struct FinalizableCell {
    header: CellHeader,
    id: u64,
    guard: Cell<Option<DropGuard>>,
}

static FINALIZABLE_KIND: CellKind = CellKind {
    name: "FinalizableCell",
    size: SizeRule::Fixed(size_of::<FinalizableCell>()),
    trace: |_, _| {},
    finalize: Some(finalize_cell),
    type_id: untyped_cell_type_id,
};
static FINALIZABLE_SHAPE: CellShape = CellShape {
    kind: &FINALIZABLE_KIND,
};

fn finalize_cell(cell: CellRef<'_>) {
    let fc = cell
        .downcast_ref::<FinalizableCell>(&FINALIZABLE_SHAPE)
        .expect("FinalizableCell");
    drop(fc.guard.take());
}

fn alloc_link(heap: &mut Heap, id: u64, next: Option<CellPtr>) -> CellPtr {
    heap.alloc_fixed(
        &LINK_SHAPE,
        LinkNode {
            header: CellHeader::new(&LINK_SHAPE),
            id,
            next: Cell::new(next),
            alt: Cell::new(None),
        },
    )
}

fn alloc_ephemeron_table(heap: &mut Heap, id: u64) -> CellPtr {
    heap.alloc_fixed(
        &EPHEMERON_SHAPE,
        EphemeronTable {
            header: CellHeader::new(&EPHEMERON_SHAPE),
            id,
            keys: [const { WeakSlot::new(None) }; EPHEMERON_CAP],
            vals: [const { WeakSlot::new(None) }; EPHEMERON_CAP],
        },
    )
}

// ---------------------------------------------------------------------------
// Core unit tests
// ---------------------------------------------------------------------------

#[test]
fn bump_alloc_and_block_reuse_for_100k_short_lived_cells() {
    let mut heap = Heap::with_config(HeapConfig {
        gc_threshold_bytes: 16 * 1024,
        max_pooled_blocks: 4,
        ..HeapConfig::default()
    });

    let first = alloc_link(&mut heap, 0, None);
    let bump_after_first = heap.bump();
    assert_eq!(heap.space_of(first), Some(CellSpace::Immix));
    assert_eq!(first.addr() & !BLOCK_MASK, IMMIX_HEADER_BYTES);
    assert!(bump_after_first.cursor > first.addr());
    assert_eq!(
        bump_after_first.limit - (first.addr() & BLOCK_MASK),
        BLOCK_SIZE
    );

    let second = alloc_link(&mut heap, 1, None);
    assert_eq!(second.addr() - first.addr(), size_of::<LinkNode>());

    let mut max_blocks = heap.stats().immix_blocks;
    for i in 0..100_000u64 {
        let _ = alloc_link(&mut heap, i, None);
        if i % 1000 == 999 {
            heap.collect(&[]);
            max_blocks = max_blocks.max(heap.stats().immix_blocks);
            assert!(heap.verify(&[]).is_ok());
        }
    }

    let stats = heap.stats();
    assert!(
        max_blocks <= 4,
        "expected bounded block reuse, saw {max_blocks} blocks"
    );
    assert_eq!(stats.live_bytes, 0);
    assert_eq!(stats.reclaimed_bytes, stats.allocated_bytes);
    assert_eq!(stats.collections, 100);
}

#[test]
fn unused_pages_skip_headers_and_cells_spanning_pages_and_can_be_reused() {
    const PAGE: usize = 4096;
    let mut heap = Heap::new();
    let mut kept = Vec::new();
    for tag in 0..32 {
        let cell = heap.alloc_fixed(
            &MEDIUM_SHAPE,
            MediumCell {
                header: CellHeader::new(&MEDIUM_SHAPE),
                tag,
                payload: [91; 600],
            },
        );
        if tag == 6 || tag == 28 {
            kept.push(cell);
        }
    }
    heap.collect(&kept);
    heap.trim_free_pools(0);
    for invalid in [0, LINE_SIZE / 2, PAGE + 1, BLOCK_SIZE, BLOCK_SIZE * 2] {
        heap.for_each_unused_page(invalid, |_| panic!("invalid page size"));
    }
    let mut reclaimed = 0;
    heap.for_each_unused_page(PAGE, |pages| {
        let start = pages.as_ptr() as usize;
        assert!(start.is_multiple_of(PAGE) && pages.len().is_multiple_of(PAGE));
        assert!(start % BLOCK_SIZE >= PAGE && start % BLOCK_SIZE + pages.len() <= BLOCK_SIZE);
        for cell in &kept {
            assert!(
                start + pages.len() <= cell.addr()
                    || start >= cell.addr() + size_of::<MediumCell>()
            );
        }
        pages.fill(core::mem::MaybeUninit::new(0xa5));
        reclaimed += pages.len();
    });
    assert!(reclaimed >= PAGE * 2);
    for cell in &kept {
        let survivor = heap
            .cell_ref(*cell)
            .expect("live")
            .downcast_ref::<MediumCell>(&MEDIUM_SHAPE)
            .expect("medium");
        assert_eq!(survivor.payload, [91; 600]);
    }
    for id in 0..1024 {
        kept.push(alloc_link(&mut heap, id, None));
    }
    assert!(heap.verify(&kept).is_ok());
}

#[test]
fn cross_line_object_preserves_all_spanned_lines_and_recycles_others() {
    let mut heap = Heap::new();
    let mut keep = Vec::new();

    for i in 0..16u64 {
        let _dead_before = alloc_link(&mut heap, i * 2, None);
        let med = heap.alloc_fixed(
            &MEDIUM_SHAPE,
            MediumCell {
                header: CellHeader::new(&MEDIUM_SHAPE),
                tag: i + 100,
                payload: [u8::try_from(i).expect("fits in u8"); 600],
            },
        );
        assert!(size_of::<MediumCell>() > 2 * LINE_SIZE);
        keep.push(med);
        let _dead_after = alloc_link(&mut heap, i * 2 + 1, None);
    }

    heap.collect(&keep);
    assert!(heap.verify(&keep).is_ok());

    let mut fresh = Vec::new();
    for i in 0..2000u64 {
        let cell = alloc_link(&mut heap, i + 10_000, None);
        let start = cell.addr();
        let end = start + size_of::<LinkNode>();
        for &m in &keep {
            let m_start = m.addr();
            let m_end = m_start + heap.cell_ref(m).expect("live").byte_size();
            assert!(
                end <= m_start || start >= m_end,
                "new cell {start:#x}..{end:#x} overlapped live cross-line cell {m_start:#x}..{m_end:#x}",
            );
        }
        fresh.push(cell);
    }

    let mut all_roots = keep.clone();
    all_roots.extend(fresh);
    assert!(heap.verify(&all_roots).is_ok());
    for (idx, &m) in keep.iter().enumerate() {
        let med = heap
            .cell_ref(m)
            .expect("live medium")
            .downcast_ref::<MediumCell>(&MEDIUM_SHAPE)
            .expect("MediumCell");
        assert_eq!(med.tag, idx as u64 + 100);
        assert!(med.payload.iter().all(|&b| usize::from(b) == idx));
    }
}

#[test]
fn large_space_alloc_survive_and_reclaim_16kib() {
    assert!(size_of::<LargeNode>() > LARGE_THRESHOLD);
    let mut heap = Heap::new();
    let keep = heap.alloc_fixed(
        &LARGE_SHAPE,
        LargeNode {
            header: CellHeader::new(&LARGE_SHAPE),
            id: 1,
            child: Cell::new(None),
            guard: Cell::new(None),
            payload: [0xAA; LARGE_THRESHOLD + 64],
        },
    );
    let drop_me = heap.alloc_fixed(
        &LARGE_SHAPE,
        LargeNode {
            header: CellHeader::new(&LARGE_SHAPE),
            id: 2,
            child: Cell::new(None),
            guard: Cell::new(None),
            payload: [0xBB; LARGE_THRESHOLD + 64],
        },
    );
    let dyn_large = alloc_dyn_array(&mut heap, 77, 2200);

    assert_eq!(heap.space_of(keep), Some(CellSpace::Large));
    assert_eq!(heap.space_of(drop_me), Some(CellSpace::Large));
    assert_eq!(heap.space_of(dyn_large), Some(CellSpace::Large));
    assert_eq!(heap.stats().large_objects, 3);

    heap.collect(&[keep]);
    assert!(heap.is_live(keep));
    assert!(!heap.is_live(drop_me));
    assert!(!heap.is_live(dyn_large));
    assert_eq!(heap.stats().large_objects, 1);
    assert!(heap.verify(&[keep]).is_ok());

    let kept = heap
        .cell_ref(keep)
        .expect("live")
        .downcast_ref::<LargeNode>(&LARGE_SHAPE)
        .expect("LargeNode");
    assert_eq!(kept.id, 1);
    assert!(kept.payload.iter().all(|&b| b == 0xAA));

    heap.collect(&[]);
    assert_eq!(heap.stats().large_objects, 0);
    assert_eq!(heap.stats().live_bytes, 0);
    assert_eq!(heap.stats().reclaimed_bytes, heap.stats().allocated_bytes);
}

#[test]
fn perm_space_immortal_and_usable_as_ephemeron_key() {
    let mut heap = Heap::new();
    let perm = heap.alloc_perm(
        &LINK_SHAPE,
        LinkNode {
            header: CellHeader::new(&LINK_SHAPE),
            id: 999,
            next: Cell::new(None),
            alt: Cell::new(None),
        },
    );
    assert_eq!(heap.space_of(perm), Some(CellSpace::Perm));

    let eph_val = alloc_link(&mut heap, 55, None);
    let table = alloc_ephemeron_table(&mut heap, 1);
    {
        let t = heap
            .cell_ref(table)
            .expect("table")
            .downcast_ref::<EphemeronTable>(&EPHEMERON_SHAPE)
            .expect("EphemeronTable");
        t.keys[0].set(Some(perm));
        t.vals[0].set(Some(eph_val));
    }

    heap.collect(&[table]);
    assert!(heap.is_live(perm));
    assert!(heap.is_live(eph_val));
    assert!(heap.verify(&[table]).is_ok());

    heap.collect(&[]);
    assert!(heap.is_live(perm));
    assert!(!heap.is_live(eph_val));
    assert_eq!(heap.stats().perm_objects, 1);
    assert_eq!(heap.stats().live_bytes, heap.stats().perm_bytes);
    assert!(heap.verify(&[]).is_ok());
}

#[test]
fn deep_linked_list_25000_no_stack_overflow_and_cycles_reclaimed() {
    let mut heap = Heap::new();
    let mut list_head: Option<CellPtr> = None;
    for i in 0..25_000u64 {
        list_head = Some(alloc_link(&mut heap, i, list_head));
    }
    let root = list_head.expect("non-empty list");

    heap.collect(&[root]);
    assert!(heap.verify(&[root]).is_ok());

    let mut count = 0usize;
    let mut cur = Some(root);
    while let Some(ptr) = cur {
        let node = heap
            .cell_ref(ptr)
            .expect("node alive")
            .downcast_ref::<LinkNode>(&LINK_SHAPE)
            .expect("LinkNode");
        count += 1;
        cur = node.next.get();
    }
    assert_eq!(count, 25_000);

    // Build cycles (self-cycle + 2-cycle + 128-cycle) with no roots.
    let self_loop = alloc_link(&mut heap, 1, None);
    heap.cell_ref(self_loop)
        .expect("live")
        .downcast_ref::<LinkNode>(&LINK_SHAPE)
        .expect("LinkNode")
        .next
        .set(Some(self_loop));

    let cyc_first = alloc_link(&mut heap, 2, None);
    let mut prev = cyc_first;
    for i in 3..130u64 {
        let next = alloc_link(&mut heap, i, Some(prev));
        prev = next;
    }
    heap.cell_ref(cyc_first)
        .expect("live")
        .downcast_ref::<LinkNode>(&LINK_SHAPE)
        .expect("LinkNode")
        .next
        .set(Some(prev));

    heap.collect(&[]);
    assert_eq!(heap.stats().live_bytes, 0);
    assert_eq!(heap.stats().reclaimed_bytes, heap.stats().allocated_bytes);
    assert!(heap.verify(&[]).is_ok());
}

#[test]
fn ephemeron_chain_fixed_point_keeps_chain_and_reclaims_when_broken() {
    let mut heap = Heap::new();
    let k1 = alloc_link(&mut heap, 1, None);
    let k2 = alloc_link(&mut heap, 2, None);
    let k3 = alloc_link(&mut heap, 3, None);
    let leaf = alloc_link(&mut heap, 4, None);
    let k4 = alloc_link(&mut heap, 5, None);
    let deep_leaf = alloc_link(&mut heap, 6, None);

    let wmap1 = alloc_ephemeron_table(&mut heap, 10);
    let wmap2 = alloc_ephemeron_table(&mut heap, 20);

    // Reverse order inside wmap1 to force multi-round fixed-point iteration.
    {
        let t1 = heap
            .cell_ref(wmap1)
            .expect("t1")
            .downcast_ref::<EphemeronTable>(&EPHEMERON_SHAPE)
            .expect("table");
        t1.keys[0].set(Some(k3));
        t1.vals[0].set(Some(leaf));
        t1.keys[1].set(Some(k2));
        t1.vals[1].set(Some(k3));
        t1.keys[2].set(Some(k1));
        t1.vals[2].set(Some(k2));
        t1.keys[3].set(Some(leaf));
        t1.vals[3].set(Some(wmap2));

        let t2 = heap
            .cell_ref(wmap2)
            .expect("t2")
            .downcast_ref::<EphemeronTable>(&EPHEMERON_SHAPE)
            .expect("table");
        t2.keys[0].set(Some(k4));
        t2.vals[0].set(Some(deep_leaf));
    }

    // Single GC cycle must transitively keep the whole chain and nested table.
    heap.collect(&[wmap1, k1, k4]);
    for cell in [k1, k2, k3, leaf, wmap2, k4, deep_leaf] {
        assert!(heap.is_live(cell), "cell should survive fixed-point");
    }
    assert!(heap.verify(&[wmap1, k1, k4]).is_ok());

    // Dropping k1 breaks the entire chain while wmap1 and k4 remain rooted.
    heap.collect(&[wmap1, k4]);
    assert!(heap.is_live(wmap1));
    assert!(heap.is_live(k4));
    for dead in [k1, k2, k3, leaf, wmap2, deep_leaf] {
        assert!(!heap.is_live(dead), "cell should be collected");
    }
    let t1 = heap
        .cell_ref(wmap1)
        .expect("t1")
        .downcast_ref::<EphemeronTable>(&EPHEMERON_SHAPE)
        .expect("table");
    for idx in 0..EPHEMERON_CAP {
        assert_eq!(t1.keys[idx].get(), None);
        assert_eq!(t1.vals[idx].get(), None);
    }
    assert!(heap.verify(&[wmap1, k4]).is_ok());
}

#[test]
fn weak_slots_preserve_live_targets_and_clear_dead_targets() {
    let mut heap = Heap::new();
    let alive = alloc_link(&mut heap, 1, None);
    let dead = alloc_link(&mut heap, 2, None);
    let perm = heap.alloc_perm(
        &LINK_SHAPE,
        LinkNode {
            header: CellHeader::new(&LINK_SHAPE),
            id: 3,
            next: Cell::new(None),
            alt: Cell::new(None),
        },
    );

    let wb_alive = heap.alloc_fixed(
        &WEAK_BOX_SHAPE,
        WeakBox {
            header: CellHeader::new(&WEAK_BOX_SHAPE),
            id: 10,
            weak: WeakSlot::new(Some(alive)),
        },
    );
    let wb_dead = heap.alloc_fixed(
        &WEAK_BOX_SHAPE,
        WeakBox {
            header: CellHeader::new(&WEAK_BOX_SHAPE),
            id: 11,
            weak: WeakSlot::new(Some(dead)),
        },
    );
    let wb_perm = heap.alloc_fixed(
        &WEAK_BOX_SHAPE,
        WeakBox {
            header: CellHeader::new(&WEAK_BOX_SHAPE),
            id: 12,
            weak: WeakSlot::new(Some(perm)),
        },
    );

    let roots = [alive, wb_alive, wb_dead, wb_perm];
    heap.collect(&roots);
    assert!(heap.verify(&roots).is_ok());

    assert_eq!(
        heap.cell_ref(wb_alive)
            .expect("live")
            .downcast_ref::<WeakBox>(&WEAK_BOX_SHAPE)
            .expect("WeakBox")
            .weak
            .get(),
        Some(alive),
    );
    assert_eq!(
        heap.cell_ref(wb_dead)
            .expect("live")
            .downcast_ref::<WeakBox>(&WEAK_BOX_SHAPE)
            .expect("WeakBox")
            .weak
            .get(),
        None,
    );
    assert_eq!(
        heap.cell_ref(wb_perm)
            .expect("live")
            .downcast_ref::<WeakBox>(&WEAK_BOX_SHAPE)
            .expect("WeakBox")
            .weak
            .get(),
        Some(perm),
    );
}

#[test]
fn finalizers_run_once_on_death_and_all_remaining_on_heap_drop() {
    let counter = Rc::new(Cell::new(0usize));
    let log = Rc::new(core::cell::RefCell::new(Vec::<u64>::new()));

    let mk_guard = |id: u64| {
        Cell::new(Some(DropGuard {
            counter: Rc::clone(&counter),
            log: Some((Rc::clone(&log), id)),
        }))
    };

    {
        let mut heap = Heap::new();
        let immix_dead = heap.alloc_fixed(
            &FINALIZABLE_SHAPE,
            FinalizableCell {
                header: CellHeader::new(&FINALIZABLE_SHAPE),
                id: 1,
                guard: mk_guard(1),
            },
        );
        let immix_live = heap.alloc_fixed(
            &FINALIZABLE_SHAPE,
            FinalizableCell {
                header: CellHeader::new(&FINALIZABLE_SHAPE),
                id: 2,
                guard: mk_guard(2),
            },
        );
        let large_dead = heap.alloc_fixed(
            &LARGE_SHAPE,
            LargeNode {
                header: CellHeader::new(&LARGE_SHAPE),
                id: 3,
                child: Cell::new(None),
                guard: mk_guard(3),
                payload: [0; LARGE_THRESHOLD + 64],
            },
        );
        let large_live = heap.alloc_fixed(
            &LARGE_SHAPE,
            LargeNode {
                header: CellHeader::new(&LARGE_SHAPE),
                id: 4,
                child: Cell::new(None),
                guard: mk_guard(4),
                payload: [0; LARGE_THRESHOLD + 64],
            },
        );
        let _perm_fin = heap.alloc_perm(
            &FINALIZABLE_SHAPE,
            FinalizableCell {
                header: CellHeader::new(&FINALIZABLE_SHAPE),
                id: 5,
                guard: mk_guard(5),
            },
        );

        heap.register_finalization(immix_dead, FinalizationToken(101));
        heap.register_finalization(immix_live, FinalizationToken(102));
        heap.register_finalization(large_dead, FinalizationToken(103));

        heap.collect(&[immix_live, large_live]);
        assert_eq!(counter.get(), 2);
        let mut cleanups: Vec<u64> = heap
            .take_pending_cleanups()
            .into_iter()
            .map(|t| t.0)
            .collect();
        cleanups.sort_unstable();
        assert_eq!(cleanups, vec![101, 103]);

        // Second GC must not re-run dead finalizers or re-queue tokens.
        heap.collect(&[immix_live, large_live]);
        assert_eq!(counter.get(), 2);
        assert!(heap.take_pending_cleanups().is_empty());
        assert!(heap.verify(&[immix_live, large_live]).is_ok());
    }

    // Dropping the heap must finalize all 3 remaining live/perm objects without leaks.
    assert_eq!(counter.get(), 5);
    let mut ids = log.borrow().clone();
    ids.sort_unstable();
    assert_eq!(ids, vec![1, 2, 3, 4, 5]);
    assert_eq!(Rc::strong_count(&counter), 1);
    assert_eq!(Rc::strong_count(&log), 1);
}

#[test]
fn verify_reports_invalid_roots_and_dangling_references() {
    let mut heap = Heap::new();
    let holder = alloc_link(&mut heap, 1, None);
    let victim = alloc_link(&mut heap, 2, None);

    heap.collect(&[holder]);
    assert!(!heap.is_live(victim));

    let err_root = heap
        .verify(&[holder, victim])
        .expect_err("dead root must fail verify");
    assert!(err_root.contains(&VerifyError::InvalidRoot(victim.addr())));

    // Inject a dangling reference into a live cell.
    heap.cell_ref(holder)
        .expect("holder alive")
        .downcast_ref::<LinkNode>(&LINK_SHAPE)
        .expect("LinkNode")
        .next
        .set(Some(victim));

    let err_edge = heap
        .verify(&[holder])
        .expect_err("dangling edge must fail verify");
    assert!(err_edge.contains(&VerifyError::DanglingReference {
        from: holder.addr(),
        target: victim.addr(),
    }));
}

#[test]
fn raw_value_tracing_ignores_scalars_and_traces_objects() {
    let mut heap = Heap::new();
    let target = alloc_link(&mut heap, 42, None);
    let arr = alloc_dyn_array(&mut heap, 1, 6);
    {
        let slots = heap.cell_ref(arr).expect("arr").payload_values();
        slots[1].set(RawValue::from_i32(-7));
        slots[2].set(RawValue::from_f64(3.25));
        slots[3].set(RawValue::HOLE);
        slots[4].set(RawValue::UNDEFINED);
        slots[5].set(RawValue::from_string_addr(0x1000).expect("aligned string"));
        slots[6].set(target.to_raw_value().expect("48-bit object addr"));
    }

    heap.collect(&[arr]);
    assert!(heap.is_live(target));
    assert!(heap.verify(&[arr]).is_ok());

    heap.cell_ref(arr).expect("arr").payload_values()[6].set(RawValue::NULL);
    heap.collect(&[arr]);
    assert!(!heap.is_live(target));
    assert!(heap.verify(&[arr]).is_ok());
}

#[test]
fn side_table_bits_and_gc_budget_signal() {
    let mut side = crate::BlockSideTable::new();
    assert!(!side.is_logged(64));
    side.set_logged(64, true);
    assert!(side.is_logged(64));
    side.set_logged(64, false);
    assert!(!side.is_logged(64));

    assert!(!side.is_pinned(128));
    side.set_pinned(128, true);
    assert!(side.is_pinned(128));
    side.set_pinned(128, false);
    assert!(!side.is_pinned(128));

    let mut heap = Heap::with_config(HeapConfig {
        gc_threshold_bytes: 512,
        ..HeapConfig::default()
    });
    assert!(!heap.should_collect());
    for i in 0..32u64 {
        let _ = alloc_link(&mut heap, i, None);
    }
    assert!(heap.should_collect());
    heap.collect(&[]);
    assert!(!heap.should_collect());
}

// ---------------------------------------------------------------------------
// Deterministic randomized graph differential oracle (>= 2500 steps)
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
        usize::try_from(self.next_u64() % u64::try_from(upper).expect("fits in u64"))
            .expect("fits in usize")
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum NodeKind {
    Link,
    DynArray(usize),
    Large,
    Weak,
    Ephemeron,
    Finalizable,
    Perm,
}

struct ModelNode {
    ptr: CellPtr,
    kind: NodeKind,
    strong: Vec<Option<usize>>,
    weak: Option<usize>,
    ephemerons: [(Option<usize>, Option<usize>); EPHEMERON_CAP],
    alive: bool,
}

struct GraphOracle {
    heap: Heap,
    nodes: Vec<ModelNode>,
    live_ids: Vec<usize>,
    roots: Vec<usize>,
    finalized_ids: Rc<core::cell::RefCell<Vec<u64>>>,
    finalized_count: Rc<Cell<usize>>,
    rng: Rng,
}

impl GraphOracle {
    fn new(seed: u64) -> Self {
        Self {
            heap: Heap::with_config(HeapConfig {
                gc_threshold_bytes: 32 * 1024,
                max_pooled_blocks: 8,
                ..HeapConfig::default()
            }),
            nodes: Vec::new(),
            live_ids: Vec::new(),
            roots: Vec::new(),
            finalized_ids: Rc::new(core::cell::RefCell::new(Vec::new())),
            finalized_count: Rc::new(Cell::new(0)),
            rng: Rng(seed),
        }
    }

    fn pick_live(&mut self) -> Option<usize> {
        (!self.live_ids.is_empty()).then(|| self.live_ids[self.rng.range(self.live_ids.len())])
    }

    fn spawn_node(&mut self) {
        let id = self.nodes.len();
        let roll = self.rng.range(100);
        let (ptr, kind, strong_slots) = if roll < 40 {
            (
                alloc_link(&mut self.heap, id as u64, None),
                NodeKind::Link,
                2,
            )
        } else if roll < 62 {
            let len = 1 + self.rng.range(6);
            let p = alloc_dyn_array(&mut self.heap, u32::try_from(id).expect("id"), len);
            (p, NodeKind::DynArray(len), len)
        } else if roll < 74 {
            let p = self.heap.alloc_fixed(
                &WEAK_BOX_SHAPE,
                WeakBox {
                    header: CellHeader::new(&WEAK_BOX_SHAPE),
                    id: id as u64,
                    weak: WeakSlot::new(None),
                },
            );
            (p, NodeKind::Weak, 0)
        } else if roll < 86 {
            (
                alloc_ephemeron_table(&mut self.heap, id as u64),
                NodeKind::Ephemeron,
                0,
            )
        } else if roll < 93 {
            let p = self.heap.alloc_fixed(
                &FINALIZABLE_SHAPE,
                FinalizableCell {
                    header: CellHeader::new(&FINALIZABLE_SHAPE),
                    id: id as u64,
                    guard: Cell::new(Some(DropGuard {
                        counter: Rc::clone(&self.finalized_count),
                        log: Some((Rc::clone(&self.finalized_ids), id as u64)),
                    })),
                },
            );
            (p, NodeKind::Finalizable, 0)
        } else if roll < 97 {
            let p = self.heap.alloc_fixed(
                &LARGE_SHAPE,
                LargeNode {
                    header: CellHeader::new(&LARGE_SHAPE),
                    id: id as u64,
                    child: Cell::new(None),
                    guard: Cell::new(Some(DropGuard {
                        counter: Rc::clone(&self.finalized_count),
                        log: Some((Rc::clone(&self.finalized_ids), id as u64)),
                    })),
                    payload: [0; LARGE_THRESHOLD + 64],
                },
            );
            (p, NodeKind::Large, 1)
        } else {
            let p = self.heap.alloc_perm(
                &LINK_SHAPE,
                LinkNode {
                    header: CellHeader::new(&LINK_SHAPE),
                    id: id as u64,
                    next: Cell::new(None),
                    alt: Cell::new(None),
                },
            );
            (p, NodeKind::Perm, 0)
        };

        self.nodes.push(ModelNode {
            ptr,
            kind,
            strong: vec![None; strong_slots],
            weak: None,
            ephemerons: [(None, None); EPHEMERON_CAP],
            alive: true,
        });
        self.live_ids.push(id);
        if self.rng.range(4) == 0 && self.roots.len() < 24 {
            self.roots.push(id);
        }
    }

    fn mutate_edge(&mut self) {
        let Some(src) = self.pick_live() else {
            return;
        };
        let target = if self.rng.range(5) == 0 {
            None
        } else {
            self.pick_live()
        };
        let target_ptr = target.map(|t| self.nodes[t].ptr);
        let src_ptr = self.nodes[src].ptr;

        match self.nodes[src].kind {
            NodeKind::Link => {
                let slot = self.rng.range(2);
                self.nodes[src].strong[slot] = target;
                let node = self
                    .heap
                    .cell_ref(src_ptr)
                    .expect("live")
                    .downcast_ref::<LinkNode>(&LINK_SHAPE)
                    .expect("LinkNode");
                if slot == 0 {
                    node.next.set(target_ptr);
                } else {
                    node.alt.set(target_ptr);
                }
            }
            NodeKind::DynArray(len) => {
                let slot = self.rng.range(len);
                self.nodes[src].strong[slot] = target;
                let raw = target_ptr.map_or(RawValue::NULL, |p| p.to_raw_value().expect("48-bit"));
                self.heap.cell_ref(src_ptr).expect("live").payload_values()[1 + slot].set(raw);
            }
            NodeKind::Large => {
                self.nodes[src].strong[0] = target;
                self.heap
                    .cell_ref(src_ptr)
                    .expect("live")
                    .downcast_ref::<LargeNode>(&LARGE_SHAPE)
                    .expect("LargeNode")
                    .child
                    .set(target_ptr);
            }
            NodeKind::Weak => {
                self.nodes[src].weak = target;
                self.heap
                    .cell_ref(src_ptr)
                    .expect("live")
                    .downcast_ref::<WeakBox>(&WEAK_BOX_SHAPE)
                    .expect("WeakBox")
                    .weak
                    .set(target_ptr);
            }
            NodeKind::Ephemeron => {
                let slot = self.rng.range(EPHEMERON_CAP);
                let val = if target.is_some() {
                    self.pick_live()
                } else {
                    None
                };
                let val_ptr = val.map(|v| self.nodes[v].ptr);
                self.nodes[src].ephemerons[slot] = (target, val);
                let table = self
                    .heap
                    .cell_ref(src_ptr)
                    .expect("live")
                    .downcast_ref::<EphemeronTable>(&EPHEMERON_SHAPE)
                    .expect("EphemeronTable");
                table.keys[slot].set(target_ptr);
                table.vals[slot].set(val_ptr);
            }
            NodeKind::Finalizable | NodeKind::Perm => {}
        }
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

    fn compute_expected_live(&self) -> HashSet<usize> {
        let mut reachable = HashSet::new();
        let mut queue = VecDeque::new();
        for (id, node) in self.nodes.iter().enumerate() {
            if node.alive && node.kind == NodeKind::Perm {
                reachable.insert(id);
            }
        }
        for &r in &self.roots {
            if self.nodes[r].alive && reachable.insert(r) {
                queue.push_back(r);
            }
        }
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
                if !reachable.contains(&id) || node.kind != NodeKind::Ephemeron {
                    continue;
                }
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
            if !added {
                break;
            }
        }
        reachable
    }

    fn collect_and_check(&mut self) {
        let expected = self.compute_expected_live();
        let root_ptrs: Vec<CellPtr> = self.roots.iter().map(|&r| self.nodes[r].ptr).collect();

        let prev_finalized: HashSet<u64> = self.finalized_ids.borrow().iter().copied().collect();
        self.heap.collect(&root_ptrs);
        assert!(self.heap.verify(&root_ptrs).is_ok());

        let new_finalized: HashSet<u64> = self.finalized_ids.borrow().iter().copied().collect();
        let node_addrs: Vec<usize> = self.nodes.iter().map(|n| n.ptr.addr()).collect();
        let mut next_live = Vec::new();
        let mut newly_dead_finalizables = HashSet::new();

        for (id, node) in self.nodes.iter_mut().enumerate() {
            if !node.alive {
                continue;
            }
            let should_live = expected.contains(&id);
            assert_eq!(
                self.heap.is_live(node.ptr),
                should_live,
                "liveness mismatch for node {id}"
            );
            if should_live {
                next_live.push(id);
                verify_live_weak_state(&self.heap, node, &expected, &node_addrs);
            } else {
                node.alive = false;
                if matches!(node.kind, NodeKind::Finalizable | NodeKind::Large) {
                    newly_dead_finalizables.insert(id as u64);
                }
            }
        }

        let delta: HashSet<u64> = new_finalized.difference(&prev_finalized).copied().collect();
        assert_eq!(delta, newly_dead_finalizables, "finalizer delta mismatch");
        self.live_ids = next_live;
        self.roots.retain(|&r| self.nodes[r].alive);

        let stats = self.heap.stats();
        assert_eq!(
            stats.live_bytes + stats.reclaimed_bytes,
            stats.allocated_bytes
        );
    }
}

fn verify_live_weak_state(
    heap: &Heap,
    node: &mut ModelNode,
    expected: &HashSet<usize>,
    node_addrs: &[usize],
) {
    if node.kind == NodeKind::Weak {
        if let Some(t) = node.weak
            && !expected.contains(&t)
        {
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
    } else if node.kind == NodeKind::Ephemeron {
        let table = heap
            .cell_ref(node.ptr)
            .expect("live table")
            .downcast_ref::<EphemeronTable>(&EPHEMERON_SHAPE)
            .expect("table");
        for slot in 0..EPHEMERON_CAP {
            if let (Some(k), _) = node.ephemerons[slot]
                && !expected.contains(&k)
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
}

#[test]
fn randomized_graph_differential_oracle_2500_steps() {
    let mut oracle = GraphOracle::new(0xDEAD_BEEF_CAFE_BABEu64);
    for step in 0..2_500usize {
        match oracle.rng.range(10) {
            0..=3 => oracle.spawn_node(),
            4..=7 => oracle.mutate_edge(),
            8 => oracle.mutate_roots(),
            _ => {
                if step % 2 == 0 {
                    oracle.collect_and_check();
                } else {
                    oracle.mutate_edge();
                }
            }
        }
        if oracle.heap.should_collect() || step % 75 == 74 {
            oracle.collect_and_check();
        }
    }

    // Drop all roots and verify full reclamation (only PermSpace survives).
    oracle.roots.clear();
    oracle.collect_and_check();

    let expected_fin_total: usize = oracle
        .nodes
        .iter()
        .filter(|n| matches!(n.kind, NodeKind::Finalizable | NodeKind::Large))
        .count();
    let perm_count = oracle
        .nodes
        .iter()
        .filter(|n| n.kind == NodeKind::Perm)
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
    assert!(
        seen.values().all(|&c| c == 1),
        "each finalizer must run exactly once"
    );
}
