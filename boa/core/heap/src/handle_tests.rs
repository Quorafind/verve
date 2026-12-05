//! Unit tests for `boa_heap` handle families, root scanning, and `#[derive(Trace)]`.

#![forbid(unsafe_code)]

use core::cell::RefCell;
use core::mem::size_of;
use std::panic::{AssertUnwindSafe, catch_unwind};

use crate::{
    CellHeader, CellKind, CellShape, Heap, HeapCell, HeapValue, Member, SizeRule, Trace, Value,
    ValueTag, WeakMember, trace_cell, untyped_cell_type_id,
};

#[derive(Debug, Default)]
struct NonTracedTag(u32);

#[repr(C)]
#[derive(Trace)]
struct GraphNode {
    header: CellHeader,
    id: u64,
    next: Member<GraphNode>,
    val: HeapValue,
    weak: WeakMember<GraphNode>,
    #[boa_heap(ignore)]
    tag: NonTracedTag,
}

impl HeapCell for GraphNode {
    fn cell_header(&self) -> CellHeader {
        self.header
    }
}

static GRAPH_KIND: CellKind = CellKind {
    name: "GraphNode",
    size: SizeRule::Fixed(size_of::<GraphNode>()),
    trace: |cell, visitor| trace_cell::<GraphNode>(cell, &GRAPH_SHAPE, visitor),
    finalize: None,
    type_id: untyped_cell_type_id,
};

static GRAPH_SHAPE: CellShape = CellShape { kind: &GRAPH_KIND };

#[repr(C)]
#[derive(boa_heap::Trace)]
struct OtherCell {
    header: CellHeader,
    code: u64,
}

impl HeapCell for OtherCell {
    fn cell_header(&self) -> CellHeader {
        self.header
    }
}

static OTHER_KIND: CellKind = CellKind {
    name: "OtherCell",
    size: SizeRule::Fixed(size_of::<OtherCell>()),
    trace: |cell, visitor| trace_cell::<OtherCell>(cell, &OTHER_SHAPE, visitor),
    finalize: None,
    type_id: untyped_cell_type_id,
};

static OTHER_SHAPE: CellShape = CellShape { kind: &OTHER_KIND };

#[derive(boa_heap::Trace)]
struct TupleWrap(Member<GraphNode>, #[boa_heap(ignore)] NonTracedTag);

#[derive(boa_heap::Trace)]
struct UnitMarker;

#[derive(boa_heap::Trace)]
enum NodePayload {
    Empty,
    Single(Member<GraphNode>),
    Pair {
        first: HeapValue,
        weak: WeakMember<GraphNode>,
        #[boa_heap(ignore)]
        note: NonTracedTag,
    },
}

#[repr(C)]
#[derive(boa_heap::Trace)]
struct GenericHolder<T: HeapCell> {
    header: CellHeader,
    child: Member<T>,
}

impl<T: HeapCell> HeapCell for GenericHolder<T> {
    fn cell_header(&self) -> CellHeader {
        self.header
    }
}

static HOLDER_KIND: CellKind = CellKind {
    name: "GenericHolder<OtherCell>",
    size: SizeRule::Fixed(size_of::<GenericHolder<OtherCell>>()),
    trace: |cell, visitor| trace_cell::<GenericHolder<OtherCell>>(cell, &HOLDER_SHAPE, visitor),
    finalize: None,
    type_id: untyped_cell_type_id,
};

static HOLDER_SHAPE: CellShape = CellShape { kind: &HOLDER_KIND };

#[repr(C)]
#[derive(boa_heap::Trace)]
struct ComplexCell {
    header: CellHeader,
    tuple: TupleWrap,
    unit: UnitMarker,
    payload: RefCell<NodePayload>,
    items: RefCell<Vec<Member<GraphNode>>>,
    opt_val: RefCell<Option<HeapValue>>,
    weaks: RefCell<Vec<WeakMember<GraphNode>>>,
}

impl HeapCell for ComplexCell {
    fn cell_header(&self) -> CellHeader {
        self.header
    }
}

static COMPLEX_KIND: CellKind = CellKind {
    name: "ComplexCell",
    size: SizeRule::Fixed(size_of::<ComplexCell>()),
    trace: |cell, visitor| trace_cell::<ComplexCell>(cell, &COMPLEX_SHAPE, visitor),
    finalize: Some(finalize_complex),
    type_id: untyped_cell_type_id,
};

static COMPLEX_SHAPE: CellShape = CellShape {
    kind: &COMPLEX_KIND,
};

fn finalize_complex(cell: crate::CellRef<'_>) {
    if let Some(c) = cell.downcast_ref::<ComplexCell>(&COMPLEX_SHAPE) {
        c.items.borrow_mut().clear();
        c.items.borrow_mut().shrink_to_fit();
        c.weaks.borrow_mut().clear();
        c.weaks.borrow_mut().shrink_to_fit();
    }
}

fn new_graph_node(id: u64) -> GraphNode {
    GraphNode {
        header: CellHeader::new(&GRAPH_SHAPE),
        id,
        next: Member::null(),
        val: HeapValue::undefined(),
        weak: WeakMember::empty(),
        tag: NonTracedTag(0),
    }
}

#[test]
fn value_round_trips_scalars_and_typed_gc_handles() {
    let mut heap = Heap::new();
    heap.scope(|heap, scope| {
        let node = heap.alloc(scope, &GRAPH_SHAPE, new_graph_node(42));
        let other = heap.alloc(
            scope,
            &OTHER_SHAPE,
            OtherCell {
                header: CellHeader::new(&OTHER_SHAPE),
                code: 7,
            },
        );

        let no_gc = heap.no_gc();
        assert_eq!(Value::from_i32(-19).as_i32(), Some(-19));
        assert_eq!(Value::from_f64(2.5).as_f64(), Some(2.5));
        assert!(Value::from_f64(f64::NAN).as_f64().is_some_and(f64::is_nan));
        assert_eq!(Value::from_bool(true).as_bool(), Some(true));
        assert_eq!(Value::from_bool(false).as_bool(), Some(false));
        assert!(Value::null().is_null());
        assert!(Value::undefined().is_undefined());
        assert!(Value::hole().is_hole());
        assert_eq!(Value::hole().tag(), ValueTag::Hole);

        let gc_node = node.get(no_gc);
        let gc_other = other.get(no_gc);
        assert!(gc_node.ptr_eq(gc_node));
        assert!(!gc_node.ptr_eq(gc_other));
        assert_eq!(gc_node.as_ref().id, 42);
        assert_eq!(gc_node.as_ref().tag.0, 0);
        assert_eq!(gc_other.as_ref().code, 7);

        let val = Value::from_gc(gc_node);
        assert!(val.is_object());
        assert_eq!(val.as_gc::<GraphNode>(no_gc), Some(gc_node));
        assert_eq!(val.as_gc::<OtherCell>(no_gc), None);
    });
}

#[test]
fn scope_nesting_escape_and_reclaim_on_exit() {
    let mut heap = Heap::new();
    let (escaped_ptr, temp_ptr, outer_from_inner_ptr, escaped_val_target_ptr) =
        heap.scope(|heap, outer| {
            let (escaped, escaped_val, temp_ptr, outer_from_inner, val_target_ptr) =
                heap.scope(|heap, inner| {
                    let a = heap.alloc(inner, &GRAPH_SHAPE, new_graph_node(1));
                    let b = heap.alloc(inner, &GRAPH_SHAPE, new_graph_node(2));
                    let c = heap.alloc(outer, &GRAPH_SHAPE, new_graph_node(3));
                    let d = heap.alloc(inner, &GRAPH_SHAPE, new_graph_node(4));
                    let lv = inner.root_value(d.get(heap.no_gc()).to_value());

                    assert_eq!(heap.live_locals(), 5);
                    heap.collect_auto();
                    assert!(heap.is_live(a.cell_ptr()));
                    assert!(heap.is_live(b.cell_ptr()));
                    assert!(heap.is_live(c.cell_ptr()));
                    assert!(heap.is_live(d.cell_ptr()));

                    let escaped = inner.escape(outer, a);
                    let escaped_val = inner.escape_value(outer, lv);
                    (escaped, escaped_val, b.cell_ptr(), c, d.cell_ptr())
                });

            // Inner scope exited: `b` is unrooted, while `escaped`, `escaped_val`, and `c` stay rooted.
            assert_eq!(heap.live_locals(), 3);
            heap.collect_auto();
            assert!(heap.verify_auto().is_ok());
            assert!(heap.is_live(escaped.cell_ptr()));
            assert!(heap.is_live(outer_from_inner.cell_ptr()));
            assert!(heap.is_live(val_target_ptr));
            assert!(!heap.is_live(temp_ptr));

            let no_gc = heap.no_gc();
            assert_eq!(escaped.get(no_gc).as_ref().id, 1);
            assert_eq!(outer_from_inner.get(no_gc).as_ref().id, 3);
            let recovered = escaped_val
                .get(no_gc)
                .as_gc::<GraphNode>(no_gc)
                .expect("escaped value still live");
            assert_eq!(recovered.as_ref().id, 4);

            (
                escaped.cell_ptr(),
                temp_ptr,
                outer_from_inner.cell_ptr(),
                val_target_ptr,
            )
        });

    assert_eq!(heap.live_locals(), 0);
    heap.collect_auto();
    assert!(heap.verify_auto().is_ok());
    assert!(!heap.is_live(escaped_ptr));
    assert!(!heap.is_live(temp_ptr));
    assert!(!heap.is_live(outer_from_inner_ptr));
    assert!(!heap.is_live(escaped_val_target_ptr));
    assert_eq!(heap.stats().live_bytes, 0);
}

#[test]
fn scope_chunk_growth_stability_and_panic_unwind_recovery() {
    let mut heap = Heap::new();
    heap.scope(|heap, outer| {
        let first = heap.alloc(outer, &GRAPH_SHAPE, new_graph_node(0));
        // Allocate across multiple 256-slot chunks to verify immobile chunk stability.
        let mut locals = Vec::with_capacity(600);
        for i in 1..=600u64 {
            locals.push(heap.alloc(outer, &GRAPH_SHAPE, new_graph_node(i)));
        }
        heap.collect_auto();
        assert!(heap.verify_auto().is_ok());
        {
            let no_gc = heap.no_gc();
            assert_eq!(first.get(no_gc).as_ref().id, 0);
            assert_eq!(locals[599].get(no_gc).as_ref().id, 600);
        }

        let before_panic = heap.live_locals();
        let res = catch_unwind(AssertUnwindSafe(|| {
            heap.scope(|heap, inner| {
                let _x = heap.alloc(inner, &GRAPH_SHAPE, new_graph_node(999));
                let _y = heap.alloc(inner, &GRAPH_SHAPE, new_graph_node(1000));
                assert_eq!(heap.live_locals(), before_panic + 2);
                panic!("simulated unwind inside inner scope");
            });
        }));
        assert!(res.is_err());
        assert_eq!(heap.live_locals(), before_panic);

        heap.collect_auto();
        assert!(heap.verify_auto().is_ok());
        assert_eq!(first.get(heap.no_gc()).as_ref().id, 0);
    });
    assert_eq!(heap.live_locals(), 0);
    heap.collect_auto();
    assert_eq!(heap.stats().live_bytes, 0);
}

#[test]
fn global_and_global_value_refcount_survival_and_slot_reuse() {
    let mut heap = Heap::new();
    let (g1, gv_obj, gv_scalar, node1_ptr, node2_ptr) = heap.scope(|heap, scope| {
        let n1 = heap.alloc(scope, &GRAPH_SHAPE, new_graph_node(10));
        let n2 = heap.alloc(scope, &GRAPH_SHAPE, new_graph_node(20));
        let no_gc = heap.no_gc();
        let g1 = heap.make_global(n1.get(no_gc));
        let gv_obj = heap.make_global_value(n2.get(no_gc).to_value());
        let gv_scalar = heap.make_global_value(Value::from_i32(1234));
        (g1, gv_obj, gv_scalar, n1.cell_ptr(), n2.cell_ptr())
    });

    assert_eq!(heap.live_globals(), 3);
    assert_eq!(g1.ref_count(), 1);
    let g1_clone = g1.clone();
    assert_eq!(g1.ref_count(), 2);
    assert_eq!(g1_clone.ref_count(), 2);

    for _ in 0..3 {
        heap.collect_auto();
        assert!(heap.verify_auto().is_ok());
        assert!(heap.is_live(node1_ptr));
        assert!(heap.is_live(node2_ptr));
    }

    let freed_slot = g1.slot_index();
    drop(g1);
    assert_eq!(g1_clone.ref_count(), 1);
    heap.collect_auto();
    assert!(heap.is_live(node1_ptr));

    let no_gc = heap.no_gc();
    assert_eq!(g1_clone.get(no_gc).as_ref().id, 10);
    assert_eq!(
        gv_obj
            .get(no_gc)
            .as_gc::<GraphNode>(no_gc)
            .expect("node2 alive")
            .as_ref()
            .id,
        20
    );
    assert_eq!(gv_scalar.get(no_gc).as_i32(), Some(1234));

    let slots_before = heap.global_table().slot_count();
    drop(g1_clone);
    assert_eq!(heap.live_globals(), 2);
    heap.collect_auto();
    assert!(!heap.is_live(node1_ptr));
    assert!(heap.is_live(node2_ptr));

    // Allocating a new Global must reuse `freed_slot` without growing slab capacity.
    let reused = heap.scope(|heap, scope| {
        let n3 = heap.alloc(scope, &GRAPH_SHAPE, new_graph_node(30));
        heap.make_global(n3.get(heap.no_gc()))
    });
    assert_eq!(reused.slot_index(), freed_slot);
    assert_eq!(heap.global_table().slot_count(), slots_before);
    assert_eq!(heap.live_globals(), 3);

    // Dropping `Heap` while globals still exist must remain memory-safe when handles drop later.
    drop(heap);
    drop(reused);
    drop(gv_obj);
    drop(gv_scalar);
}

#[test]
fn member_heap_value_and_weak_member_trace_and_clear() {
    let mut heap = Heap::new();
    let root = heap.scope(|heap, scope| {
        let parent = heap.alloc(scope, &GRAPH_SHAPE, new_graph_node(1));
        let strong_child = heap.alloc(scope, &GRAPH_SHAPE, new_graph_node(2));
        let val_child = heap.alloc(scope, &GRAPH_SHAPE, new_graph_node(3));
        let weak_only = heap.alloc(scope, &GRAPH_SHAPE, new_graph_node(4));

        {
            let no_gc = heap.no_gc();
            let p = parent.get(no_gc);
            p.as_ref().next.set(p, strong_child.get(no_gc), heap);
            p.as_ref().val.set(p, val_child.get(no_gc).to_value(), heap);
            p.as_ref().weak.set(Some(weak_only.get(no_gc)));
            assert!(!p.as_ref().next.is_null());
            assert!(!p.as_ref().weak.is_empty());
        }

        let g_parent = heap.make_global(parent.get(heap.no_gc()));
        (
            g_parent,
            strong_child.cell_ptr(),
            val_child.cell_ptr(),
            weak_only.cell_ptr(),
        )
    });

    let (g_parent, strong_ptr, val_ptr, weak_ptr) = root;
    heap.collect_auto();
    assert!(heap.verify_auto().is_ok());
    assert!(heap.is_live(strong_ptr));
    assert!(heap.is_live(val_ptr));
    assert!(!heap.is_live(weak_ptr));

    {
        let no_gc = heap.no_gc();
        let p = g_parent.get(no_gc);
        assert_eq!(p.as_ref().next.get(no_gc).map(|g| g.as_ref().id), Some(2));
        assert_eq!(
            p.as_ref()
                .val
                .get(no_gc)
                .as_gc::<GraphNode>(no_gc)
                .map(|g| g.as_ref().id),
            Some(3)
        );
        // Dead weak target was automatically cleared by GC.
        assert!(p.as_ref().weak.is_empty());
        assert_eq!(p.as_ref().weak.get(no_gc), None);

        // Clear strong references and replace HeapValue with a scalar.
        p.as_ref().next.clear();
        p.as_ref().val.set(p, Value::from_i32(77), &heap);
    }

    heap.collect_auto();
    assert!(heap.verify_auto().is_ok());
    assert!(!heap.is_live(strong_ptr));
    assert!(!heap.is_live(val_ptr));
    assert_eq!(
        g_parent
            .get(heap.no_gc())
            .as_ref()
            .val
            .get(heap.no_gc())
            .as_i32(),
        Some(77)
    );
}

fn alloc_complex_fixture(
    heap: &mut Heap,
) -> (
    crate::Global<ComplexCell>,
    crate::Global<GenericHolder<OtherCell>>,
    [crate::CellPtr; 7],
) {
    heap.scope(|heap, scope| {
        let n_tuple = heap.alloc(scope, &GRAPH_SHAPE, new_graph_node(100));
        let n_enum_strong = heap.alloc(scope, &GRAPH_SHAPE, new_graph_node(101));
        let n_enum_weak = heap.alloc(scope, &GRAPH_SHAPE, new_graph_node(102));
        let n_vec = heap.alloc(scope, &GRAPH_SHAPE, new_graph_node(103));
        let n_opt = heap.alloc(scope, &GRAPH_SHAPE, new_graph_node(104));
        let n_weak_vec_dead = heap.alloc(scope, &GRAPH_SHAPE, new_graph_node(105));
        let other = heap.alloc(
            scope,
            &OTHER_SHAPE,
            OtherCell {
                header: CellHeader::new(&OTHER_SHAPE),
                code: 55,
            },
        );

        let complex_init = {
            let no_gc = heap.no_gc();
            ComplexCell {
                header: CellHeader::new(&COMPLEX_SHAPE),
                tuple: TupleWrap(Member::new(n_tuple.get(no_gc)), NonTracedTag(1)),
                unit: UnitMarker,
                payload: RefCell::new(NodePayload::Pair {
                    first: HeapValue::new(n_enum_strong.get(no_gc).to_value()),
                    weak: WeakMember::new(n_enum_weak.get(no_gc)),
                    note: NonTracedTag(2),
                }),
                items: RefCell::new(vec![Member::new(n_vec.get(no_gc))]),
                opt_val: RefCell::new(Some(HeapValue::new(n_opt.get(no_gc).to_value()))),
                weaks: RefCell::new(vec![
                    WeakMember::new(n_vec.get(no_gc)),
                    WeakMember::new(n_weak_vec_dead.get(no_gc)),
                ]),
            }
        };
        let complex = heap.alloc(scope, &COMPLEX_SHAPE, complex_init);
        let holder_init = GenericHolder {
            header: CellHeader::new(&HOLDER_SHAPE),
            child: Member::new(other.get(heap.no_gc())),
        };
        let holder = heap.alloc(scope, &HOLDER_SHAPE, holder_init);

        let no_gc = heap.no_gc();
        (
            heap.make_global(complex.get(no_gc)),
            heap.make_global(holder.get(no_gc)),
            [
                n_tuple.cell_ptr(),
                n_enum_strong.cell_ptr(),
                n_enum_weak.cell_ptr(),
                n_vec.cell_ptr(),
                n_opt.cell_ptr(),
                n_weak_vec_dead.cell_ptr(),
                other.cell_ptr(),
            ],
        )
    })
}

#[test]
fn derive_trace_traces_enums_vecs_options_generics_and_weak_vecs() {
    let mut heap = Heap::new();
    let (g_complex, g_holder, ptrs) = alloc_complex_fixture(&mut heap);

    heap.collect_auto();
    assert!(heap.verify_auto().is_ok());

    // Strong targets stay alive; weak-only targets are collected and cleared.
    assert!(heap.is_live(ptrs[0]));
    assert!(heap.is_live(ptrs[1]));
    assert!(!heap.is_live(ptrs[2]));
    assert!(heap.is_live(ptrs[3]));
    assert!(heap.is_live(ptrs[4]));
    assert!(!heap.is_live(ptrs[5]));
    assert!(heap.is_live(ptrs[6]));

    {
        let no_gc = heap.no_gc();
        let c = g_complex.get(no_gc).as_ref();
        assert_eq!(c.tuple.1.0, 1);
        let weaks = c.weaks.borrow();
        assert_eq!(weaks[0].get(no_gc).map(|g| g.as_ref().id), Some(103));
        assert!(weaks[1].is_empty());
        if let NodePayload::Pair { weak, note, .. } = &*c.payload.borrow() {
            assert!(weak.is_empty());
            assert_eq!(note.0, 2);
        } else {
            panic!("expected NodePayload::Pair");
        }
        assert_eq!(
            g_holder
                .get(no_gc)
                .as_ref()
                .child
                .get(no_gc)
                .map(|o| o.as_ref().code),
            Some(55)
        );

        // Switch enum variant to tuple variant `Single` holding the tuple node, then drop Option.
        let kept = c.tuple.0.get(no_gc).expect("tuple node alive");
        *c.payload.borrow_mut() = NodePayload::Single(Member::new(kept));
        *c.opt_val.borrow_mut() = None;
    }

    heap.collect_auto();
    assert!(heap.verify_auto().is_ok());
    assert!(!heap.is_live(ptrs[1]));
    assert!(!heap.is_live(ptrs[4]));
    assert!(heap.is_live(ptrs[0]));
    assert!(heap.is_live(ptrs[3]));

    // Switch enum variant to Empty and clear tuple strong ref so `ptrs[0]` is reclaimed.
    {
        let c = g_complex.get(heap.no_gc()).as_ref();
        *c.payload.borrow_mut() = NodePayload::Empty;
        c.tuple.0.clear();
    }
    heap.collect_auto();
    assert!(heap.verify_auto().is_ok());
    assert!(!heap.is_live(ptrs[0]));
    assert!(heap.is_live(ptrs[3]));
}
