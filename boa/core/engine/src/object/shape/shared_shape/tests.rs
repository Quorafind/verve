use crate::{
    JsObject, JsSymbol,
    object::{shape::slot::SlotAttributes, trace_gc_into_heap},
    property::PropertyKey,
};

use super::{SharedShape, TransitionKey};

fn collect_shape(heap: &mut boa_heap::Heap, shape: &SharedShape) {
    let mut visitor = boa_heap::Visitor::new();
    trace_gc_into_heap(shape, &mut visitor);
    heap.collect_with_roots_visitor(&visitor);
}

#[test]
fn test_prune_property_on_counter_limit() {
    let mut heap = boa_heap::Heap::new();
    let shape = SharedShape::root_in(&mut heap);

    for i in 0..255 {
        assert_eq!(
            shape.forward_transitions().property_transitions_count(),
            (i, i as u8)
        );

        shape.insert_property_transition(
            TransitionKey {
                property_key: PropertyKey::Symbol(JsSymbol::new(None).unwrap()),
                attributes: SlotAttributes::all(),
            },
            &mut heap,
        );
    }

    assert_eq!(
        shape.forward_transitions().property_transitions_count(),
        (255, 255)
    );

    collect_shape(&mut heap, &shape);

    {
        shape.insert_property_transition(
            TransitionKey {
                property_key: PropertyKey::Symbol(JsSymbol::new(None).unwrap()),
                attributes: SlotAttributes::all(),
            },
            &mut heap,
        );
    }

    assert_eq!(
        shape.forward_transitions().property_transitions_count(),
        (1, 0)
    );

    {
        shape.insert_property_transition(
            TransitionKey {
                property_key: PropertyKey::Symbol(JsSymbol::new(None).unwrap()),
                attributes: SlotAttributes::all(),
            },
            &mut heap,
        );
    }

    assert_eq!(
        shape.forward_transitions().property_transitions_count(),
        (2, 1)
    );

    collect_shape(&mut heap, &shape);

    assert_eq!(
        shape.forward_transitions().property_transitions_count(),
        (2, 1)
    );
}

#[test]
fn test_prune_prototype_on_counter_limit() {
    let mut heap = boa_heap::Heap::new();
    let shape = SharedShape::root_in(&mut heap);

    assert_eq!(
        shape.forward_transitions().prototype_transitions_count(),
        (0, 0)
    );

    for i in 0..255 {
        assert_eq!(
            shape.forward_transitions().prototype_transitions_count(),
            (i, i as u8)
        );

        let proto = JsObject::with_null_proto_in(&mut heap);
        shape.change_prototype_transition(Some(proto), &mut heap);
    }

    collect_shape(&mut heap, &shape);

    assert_eq!(
        shape.forward_transitions().prototype_transitions_count(),
        (255, 255)
    );

    {
        let proto = JsObject::with_null_proto_in(&mut heap);
        shape.change_prototype_transition(Some(proto), &mut heap);
    }

    assert_eq!(
        shape.forward_transitions().prototype_transitions_count(),
        (1, 0)
    );

    {
        let proto = JsObject::with_null_proto_in(&mut heap);
        shape.change_prototype_transition(Some(proto), &mut heap);
    }

    assert_eq!(
        shape.forward_transitions().prototype_transitions_count(),
        (2, 1)
    );

    collect_shape(&mut heap, &shape);

    assert_eq!(
        shape.forward_transitions().prototype_transitions_count(),
        (2, 1)
    );
}
