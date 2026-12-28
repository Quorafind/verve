use boa_jit_abi::ObjectFlags;

use crate::{
    Context,
    builtins::OrdinaryObject,
    heap::TracedValue,
    object::{
        cell::{alloc_ordinary_cell_in, cell_set_inobject},
        shape::{slot::SlotAttributes, v2::ShapeCell},
    },
    property::PropertyKey,
    vm::opcode::{IndexOperand, Operation, RegisterOperand},
};

/// `StoreEmptyObject` implements the Opcode Operation for `Opcode::StoreEmptyObject`
///
/// Operation:
///  - Store empty object `{}` in dst.
#[derive(Debug, Clone, Copy)]
pub struct StoreEmptyObject;

impl StoreEmptyObject {
    #[inline(always)]
    pub fn operation(dst: RegisterOperand, context: &mut Context) {
        let o = context
            .vm
            .realm()
            .intrinsics()
            .templates()
            .ordinary_object()
            .create_in(OrdinaryObject, Vec::default(), &mut context.heap);
        context.vm.set_register(dst.into(), o.into());
    }
}

impl Operation for StoreEmptyObject {
    const NAME: &'static str = "StoreEmptyObject";
    const INSTRUCTION: &'static str = "INST - StoreEmptyObject";
    const COST: u8 = 1;
}

/// Allocates an `OrdinaryObjectCell` directly at its final pre-built [`ShapeCell`].
#[derive(Debug, Clone, Copy)]
pub struct StoreObjectLiteral;

impl StoreObjectLiteral {
    #[inline(always)]
    pub fn operation((dst, index): (RegisterOperand, IndexOperand), context: &mut Context) {
        let idx = u32::from(index) as usize;
        let proto = context
            .vm
            .realm()
            .intrinsics()
            .constructors()
            .object()
            .prototype();
        let hit = context.vm.frame().code_block.object_literals[idx]
            .cached_shape
            .get(proto.cell_ptr());
        let shape = hit.unwrap_or_else(|| {
            let keys = context.vm.frame().code_block.object_literals[idx]
                .keys
                .to_vec();
            let cap = u16::try_from(keys.len()).expect("object literal key count fits in u16");
            let mut s = context
                .vm
                .realm()
                .ordinary_literal_root(cap, &mut context.heap);
            let a = SlotAttributes::WRITABLE
                | SlotAttributes::ENUMERABLE
                | SlotAttributes::CONFIGURABLE;
            for k in keys {
                s = ShapeCell::transition_add_property_in(
                    s,
                    PropertyKey::String(k),
                    a,
                    &mut context.heap,
                );
            }
            context.vm.frame().code_block.object_literals[idx]
                .cached_shape
                .set(s, proto.cell_ptr());
            s
        });
        let obj = alloc_ordinary_cell_in(shape, ObjectFlags::EMPTY, &mut context.heap);
        // 分配完直接交给当前帧持有，写回寄存器前不允许触发 GC。
        context
            .vm
            .set_register_raw(dst.into(), TracedValue::from_cell_ptr(obj));
    }
}

impl Operation for StoreObjectLiteral {
    const NAME: &'static str = "StoreObjectLiteral";
    const INSTRUCTION: &'static str = "INST - StoreObjectLiteral";
    const COST: u8 = 2;
}

/// Writes a property value directly into an in-object slot of a freshly allocated object literal.
#[derive(Debug, Clone, Copy)]
pub struct InitInObjectSlot;

impl InitInObjectSlot {
    #[inline(always)]
    pub fn operation(
        (object, value, index): (RegisterOperand, RegisterOperand, IndexOperand),
        context: &mut Context,
    ) {
        let obj = context
            .vm
            .get_register_slot(object.into())
            .as_cell_ptr()
            .expect("InitInObjectSlot target");
        // 克隆槽值会保留引用计数。空洞和原先转成 JS 值时一样按 undefined 写入。
        let source = context.vm.get_register_slot(value.into());
        let val = if source.is_hole() {
            TracedValue::undefined()
        } else {
            source.clone()
        };
        cell_set_inobject(obj, u32::from(index) as usize, val);
    }
}

impl Operation for InitInObjectSlot {
    const NAME: &'static str = "InitInObjectSlot";
    const INSTRUCTION: &'static str = "INST - InitInObjectSlot";
    const COST: u8 = 1;
}
