use boa_jit_abi::{ElementsKind, ObjectFlags};

use crate::{
    Context, JsExpect, JsResult,
    builtins::Array,
    object::{
        cell::{alloc_array_cell_in, cell_header},
        cell_to_js_object,
        elements::Elements,
        shape::v2::ShapeCell,
    },
    string::StaticJsStrings,
    vm::opcode::{IndexOperand, Operation, RegisterOperand},
};

/// `StoreNewArray` implements the Opcode Operation for `Opcode::StoreNewArray`
///
/// Operation:
///  - Store an empty array in dst.
#[derive(Debug, Clone, Copy)]
pub(crate) struct StoreNewArray;

impl StoreNewArray {
    #[inline(always)]
    pub(crate) fn operation(array: RegisterOperand, context: &mut Context) {
        let value = context
            .vm
            .realm()
            .intrinsics()
            .templates()
            .array()
            .create_array_in(0, None, ElementsKind::Empty, &mut context.heap);
        context.vm.set_register(array.into(), value.into());
    }
}

impl Operation for StoreNewArray {
    const NAME: &'static str = "StoreNewArray";
    const INSTRUCTION: &'static str = "INST - StoreNewArray";
    const COST: u8 = 3;
}

/// Allocates an `ArrayObjectCell` sharing a lazily built COW `ElementsCell` template.
#[derive(Debug, Clone, Copy)]
pub(crate) struct StoreArrayLiteral;

impl StoreArrayLiteral {
    #[inline(always)]
    pub(crate) fn operation((dst, index): (RegisterOperand, IndexOperand), context: &mut Context) {
        let idx = u32::from(index) as usize;
        let (len, kind, has_tpl) = {
            let s = &context.vm.frame().code_block.array_literals[idx];
            (
                s.elements.len() as u32,
                s.elements_kind,
                s.elements_template.get().is_some(),
            )
        };
        if !has_tpl {
            let elems_src = context.vm.frame().code_block.array_literals[idx]
                .elements
                .to_vec();
            let elems = Elements::alloc_in(len, &mut context.heap);
            for (i, e) in elems_src.iter().enumerate() {
                if !matches!(e, crate::vm::ArrayLiteralElement::Hole) {
                    elems.set_raw(i as u32, e.to_traced_value());
                }
            }
            elems.set_cow(true);
            let cb = &context.vm.frame().code_block;
            cb.array_literals[idx]
                .elements_template
                .set(elems.cell_ptr());
            cb.mark_dirty();
        }
        let intr = context.vm.realm().intrinsics();
        let proto = intr.constructors().array().prototype();
        let hit = context.vm.frame().code_block.array_literals[idx]
            .cached_shape
            .get(proto.cell_ptr());
        let shape = hit.unwrap_or_else(|| {
            let base = intr.templates().array().shape().cell_ptr();
            let t = ShapeCell::transition_elements_kind_in(base, kind, &mut context.heap);
            context.vm.frame().code_block.array_literals[idx]
                .cached_shape
                .set(t, proto.cell_ptr());
            t
        });
        let arr = alloc_array_cell_in(shape, ObjectFlags::EMPTY, len, &mut context.heap);
        let tpl = context.vm.frame().code_block.array_literals[idx]
            .elements_template
            .get()
            .expect("COW template");
        cell_header(arr).set_elements(arr, tpl.to_raw_value().expect("ElementsCell RawValue"));
        context
            .vm
            .set_register(dst.into(), cell_to_js_object::<Array>(arr).upcast().into());
    }
}

impl Operation for StoreArrayLiteral {
    const NAME: &'static str = "StoreArrayLiteral";
    const INSTRUCTION: &'static str = "INST - StoreArrayLiteral";
    const COST: u8 = 2;
}

/// `PushValueToArray` implements the Opcode Operation for `Opcode::PushValueToArray`
///
/// Operation:
///  - Push a value to an array.
#[derive(Debug, Clone, Copy)]
pub(crate) struct PushValueToArray;

impl PushValueToArray {
    #[inline(always)]
    pub(crate) fn operation(
        (value, array): (RegisterOperand, RegisterOperand),
        context: &mut Context,
    ) -> JsResult<()> {
        let value = context.vm.get_register(value.into()).clone();
        let o = context
            .vm
            .get_register(array.into())
            .as_object()
            .js_expect("should be an object")?;

        // Fast path: push directly to dense `ElementsCell` and advance inline `length`.
        if o.is_array()
            && !o.is_prototype_or_watched()
            && o.borrow_mut()
                .properties_mut()
                .push_dense_array_in(&value, &mut context.heap)
        {
            return Ok(());
        }

        // Slow path: fall through to the generic property machinery.
        let len = o
            .length_of_array_like(context)
            .js_expect("should have 'length' property")?;
        o.create_data_property_or_throw(len, value, context)
            .js_expect("should be able to create new data property")?;
        Ok(())
    }
}

impl Operation for PushValueToArray {
    const NAME: &'static str = "PushValueToArray";
    const INSTRUCTION: &'static str = "INST - PushValueToArray";
    const COST: u8 = 3;
}

/// `PushElisionToArray` implements the Opcode Operation for `Opcode::PushElisionToArray`
///
/// Operation:
///  - Push an empty element/hole to an array.
#[derive(Debug, Clone, Copy)]
pub(crate) struct PushElisionToArray;

impl PushElisionToArray {
    #[inline(always)]
    pub(crate) fn operation(array: RegisterOperand, context: &mut Context) -> JsResult<()> {
        let array = context.vm.get_register(array.into()).clone();
        let o = array.as_object().js_expect("should always be an object")?;
        if o.is_array()
            && !o.is_prototype_or_watched()
            && o.borrow_mut()
                .properties_mut()
                .push_elision_in(&mut context.heap)
        {
            return Ok(());
        }
        let len = o
            .length_of_array_like(context)
            .js_expect("arrays should always have a 'length' property")?;
        o.set(StaticJsStrings::LENGTH, len + 1, true, context)?;
        Ok(())
    }
}

impl Operation for PushElisionToArray {
    const NAME: &'static str = "PushElisionToArray";
    const INSTRUCTION: &'static str = "INST - PushElisionToArray";
    const COST: u8 = 3;
}

/// `PushIteratorToArray` implements the Opcode Operation for `Opcode::PushIteratorToArray`
///
/// Operation:
///  - Push all iterator values to an array.
#[derive(Debug, Clone, Copy)]
pub(crate) struct PushIteratorToArray;

impl PushIteratorToArray {
    #[inline(always)]
    pub(crate) fn operation(array: RegisterOperand, context: &mut Context) -> JsResult<()> {
        let array = context.vm.get_register(array.into()).clone();
        let mut iterator = context
            .vm
            .frame_mut()
            .iterators
            .pop()
            .js_expect("iterator stack should have at least an iterator")?
            .into_rooted_with_context(context);
        while let Some(next) = iterator.step_value(context)? {
            Array::push(&array, &[next], context)?;
        }
        Ok(())
    }
}

impl Operation for PushIteratorToArray {
    const NAME: &'static str = "PushIteratorToArray";
    const INSTRUCTION: &'static str = "INST - PushIteratorToArray";
    const COST: u8 = 8;
}
