use crate::{
    Context, JsExpect, JsResult,
    builtins::{
        Array,
        iterable::{
            IteratorRecord, Step, StoredIteratorRecord, create_iter_result_object,
            entry_destructuring_is_unobservable,
        },
    },
    js_string,
    object::protectors::ProtectorKind,
    vm::{
        GeneratorResumeKind,
        opcode::{IndexOperand, Operation, RegisterOperand},
    },
};

/// `IteratorPop` implements the Opcode Operation for `Opcode::IteratorPop`
///
/// Operation:
///  - Pops the last iterator on the iterators stack.
///
/// Registers (out):
///  - iterator: `JsObject`.
///  - next: `JsValue`.
#[derive(Debug, Clone, Copy)]
pub(crate) struct IteratorPop;

impl IteratorPop {
    #[inline(always)]
    pub(crate) fn operation(
        (iterator, next): (RegisterOperand, RegisterOperand),
        context: &mut Context,
    ) -> JsResult<()> {
        let iterator_record = context
            .vm
            .frame_mut()
            .iterators
            .pop()
            .js_expect("iterator stack should have at least an iterator")?
            .into_rooted_with_context(context);

        context
            .vm
            .set_register(iterator.into(), iterator_record.iterator().into());
        context
            .vm
            .set_register(next.into(), iterator_record.next_method());

        Ok(())
    }
}

impl Operation for IteratorPop {
    const NAME: &'static str = "IteratorPop";
    const INSTRUCTION: &'static str = "INST - IteratorPop";
    const COST: u8 = 3;
}

/// `IteratorPush` implements the Opcode Operation for `Opcode::IteratorPush`
///
/// Operation:
///  - Pushes an iterator on the iterators stack
///
/// Registers (in):
///  - iterator: `JsObject`.
///  - next: `JsValue`.
#[derive(Debug, Clone, Copy)]
pub(crate) struct IteratorPush;

impl IteratorPush {
    #[inline(always)]
    pub(crate) fn operation(
        (iterator, next): (RegisterOperand, RegisterOperand),
        context: &mut Context,
    ) -> JsResult<()> {
        let iterator = context
            .vm
            .get_register(iterator.into())
            .as_object()
            .js_expect("iterator should be an object")?;
        let next = context.vm.get_register(next.into()).clone();

        context
            .vm
            .frame_mut()
            .iterators
            .push(IteratorRecord::new(iterator, next).into_stored());

        Ok(())
    }
}

impl Operation for IteratorPush {
    const NAME: &'static str = "IteratorPush";
    const INSTRUCTION: &'static str = "INST - IteratorPush";
    const COST: u8 = 3;
}

/// `IteratorUpdateResult` implements the Opcode Operation for `Opcode::IteratorUpdateResult`
///
/// Operation:
///  - Updates the result of the currently active iterator.
///
/// Registers (inout):
///  - result: `JsValue` (in), `bool` (out) with the `done` value of the iterator.
#[derive(Debug, Clone, Copy)]
pub(crate) struct IteratorUpdateResult;

impl IteratorUpdateResult {
    #[inline(always)]
    pub(crate) fn operation(result: RegisterOperand, context: &mut Context) -> JsResult<()> {
        let mut iterator = context
            .vm
            .frame_mut()
            .iterators
            .pop()
            .js_expect("iterator stack should have at least an iterator")?
            .into_rooted_with_context(context);
        let result_v = context.vm.take_register(result.into());
        iterator.update_result(result_v, context)?;
        context
            .vm
            .set_register(result.into(), iterator.done().into());
        context
            .vm
            .frame_mut()
            .iterators
            .push(iterator.into_stored());

        Ok(())
    }
}

impl Operation for IteratorUpdateResult {
    const NAME: &'static str = "IteratorUpdateResult";
    const INSTRUCTION: &'static str = "INST - IteratorUpdateResult";
    const COST: u8 = 2;
}

/// `IteratorNext` implements the Opcode Operation for `Opcode::IteratorNext`
///
/// Operation:
///  - Calls the `next` method of `iterator`, updating its record with the next value.
#[derive(Debug, Clone, Copy)]
pub(crate) struct IteratorNext;

impl IteratorNext {
    #[inline(always)]
    pub(crate) fn operation((): (), context: &mut Context) -> JsResult<()> {
        // Fast path: inline array iterator (zero `ArrayIterator` allocation, stepped in place).
        if context
            .vm
            .frame()
            .iterators
            .last()
            .is_some_and(StoredIteratorRecord::is_inline_array)
        {
            let expected_proto_ptr = context
                .intrinsics()
                .constructors()
                .array()
                .prototype()
                .cell_ptr();
            let no_elements_intact = context.protectors().is_intact(ProtectorKind::NoElements);
            let slow = context
                .vm
                .frame_mut()
                .iterators
                .last_mut()
                .expect("iterator on the call frame must exist")
                .try_advance_inline_array_fast(expected_proto_ptr, no_elements_intact);
            if let Some((array, idx)) = slow {
                let step = array.get(idx, context).map(Some);
                let record = context
                    .vm
                    .frame_mut()
                    .iterators
                    .last_mut()
                    .expect("iterator on the call frame must exist");
                record.finish_unboxed_step(step, None)?;
            }
            return Ok(());
        }

        // A built-in iterator is stepped where it sits: nothing in its `next` can reach this
        // frame's iterator stack, so the record need not be taken out and put back.
        if let Some((stepper, iter_cell)) = context
            .vm
            .frame()
            .iterators
            .last()
            .and_then(|record| Some((record.stepper()?, record.iterator_cell_ptr())))
        {
            if matches!(stepper, crate::builtins::iterable::Stepper::Map) {
                match crate::builtins::map::map_iterator::MapIterator::advance_raw_cell(iter_cell) {
                    crate::builtins::map::map_iterator::RawMapStep::Next(first, second) => {
                        let record = context
                            .vm
                            .frame_mut()
                            .iterators
                            .last_mut()
                            .expect("iterator on the call frame must exist");
                        record.finish_unboxed_raw_step(Some((first, second)));
                        return Ok(());
                    }
                    crate::builtins::map::map_iterator::RawMapStep::Done => {
                        let record = context
                            .vm
                            .frame_mut()
                            .iterators
                            .last_mut()
                            .expect("iterator on the call frame must exist");
                        record.finish_unboxed_raw_step(None);
                        return Ok(());
                    }
                    crate::builtins::map::map_iterator::RawMapStep::NotApplicable => {}
                }
            }
            if matches!(stepper, crate::builtins::iterable::Stepper::RegExpString) {
                match crate::builtins::RegExp::try_fast_iterator_step_cell(iter_cell, context) {
                    crate::builtins::regexp::FastIterStep::Next(cell) => {
                        let record = context
                            .vm
                            .frame_mut()
                            .iterators
                            .last_mut()
                            .expect("iterator on the call frame must exist");
                        record.finish_unboxed_cell_step(Some(cell));
                        return Ok(());
                    }
                    crate::builtins::regexp::FastIterStep::Done => {
                        let record = context
                            .vm
                            .frame_mut()
                            .iterators
                            .last_mut()
                            .expect("iterator on the call frame must exist");
                        record.finish_unboxed_cell_step(None);
                        return Ok(());
                    }
                    crate::builtins::regexp::FastIterStep::Fallback => {}
                }
            }
            let iterator = context
                .vm
                .frame()
                .iterators
                .last()
                .expect("iterator on the call frame must exist")
                .iterator();
            let mut second = None;
            let step = stepper.advance(&iterator, context, &mut second);
            let record = context
                .vm
                .frame_mut()
                .iterators
                .last_mut()
                .expect("iterator on the call frame must exist");
            record.finish_unboxed_step(step, second)?;
            return Ok(());
        }

        let mut iterator = context
            .vm
            .frame_mut()
            .iterators
            .pop()
            .expect("iterator stack should have at least an iterator")
            .into_rooted_with_context(context);

        iterator.step(context)?;

        context
            .vm
            .frame_mut()
            .iterators
            .push(iterator.into_stored());

        Ok(())
    }
}

impl Operation for IteratorNext {
    const NAME: &'static str = "IteratorNext";
    const INSTRUCTION: &'static str = "INST - IteratorNext";
    const COST: u8 = 6;
}

/// `IteratorFinishAsyncNext` implements the Opcode Operation for `Opcode::IteratorFinishAsyncNext`.
///
/// Operation:
///  - Finishes the call to `Opcode::IteratorNext` within a `for await` loop by setting the current
///    result of the current iterator.
#[derive(Debug, Clone, Copy)]
pub(crate) struct IteratorFinishAsyncNext;

impl IteratorFinishAsyncNext {
    #[inline(always)]
    pub(crate) fn operation(
        (resume_kind, value): (RegisterOperand, RegisterOperand),
        context: &mut Context,
    ) -> JsResult<()> {
        let mut iterator = context
            .vm
            .frame_mut()
            .iterators
            .pop()
            .expect("iterator on the call frame must exist")
            .into_rooted_with_context(context);

        let resume_kind = context
            .vm
            .get_register(resume_kind.into())
            .to_generator_resume_kind();

        if matches!(resume_kind, GeneratorResumeKind::Throw) {
            // If after awaiting the `next` call the iterator returned an error, it can be considered
            // as poisoned, meaning we can remove it from the iterator stack to avoid calling
            // cleanup operations on it.
            return Ok(());
        }

        let value = context.vm.get_register(value.into());
        iterator.update_result(value.clone(), context)?;
        context
            .vm
            .frame_mut()
            .iterators
            .push(iterator.into_stored());
        Ok(())
    }
}

impl Operation for IteratorFinishAsyncNext {
    const NAME: &'static str = "IteratorFinishAsyncNext";
    const INSTRUCTION: &'static str = "INST - IteratorFinishAsyncNext";
    const COST: u8 = 5;
}

/// `IteratorResult` implements the Opcode Operation for `Opcode::IteratorResult`
///
/// Operation:
///  - Gets the last iteration result of the current iterator record.
#[derive(Debug, Clone, Copy)]
pub(crate) struct IteratorResult;

impl IteratorResult {
    #[inline(always)]
    pub(crate) fn operation(value: RegisterOperand, context: &mut Context) {
        let iterator = context
            .vm
            .frame()
            .iterators
            .last()
            .expect("iterator on the call frame must exist")
            .clone()
            .into_rooted_with_context(context);
        let last_result = iterator.last_result_object(context);
        context.vm.set_register(value.into(), last_result.into());
    }
}

impl Operation for IteratorResult {
    const NAME: &'static str = "IteratorResult";
    const INSTRUCTION: &'static str = "INST - IteratorResult";
    const COST: u8 = 3;
}

/// `IteratorValue` implements the Opcode Operation for `Opcode::IteratorValue`
///
/// Operation:
///  - Gets the `value` property of the current iterator record.
#[derive(Debug, Clone, Copy)]
pub(crate) struct IteratorValue;

impl IteratorValue {
    #[inline(always)]
    pub(crate) fn operation(value: RegisterOperand, context: &mut Context) -> JsResult<()> {
        let record = context.vm.frame().iterators.last();
        if let Some(iter_value) = record.and_then(StoredIteratorRecord::unboxed_value) {
            context.vm.set_register(value.into(), iter_value);
            return Ok(());
        }
        if let Some(step) = record.and_then(StoredIteratorRecord::unboxed_step) {
            let iter_value = step.into_value(context);
            context.vm.set_register(value.into(), iter_value);
            return Ok(());
        }

        let mut iterator = context
            .vm
            .frame_mut()
            .iterators
            .pop()
            .expect("iterator on the call frame must exist")
            .into_rooted_with_context(context);

        let iter_value = iterator.value(context)?;
        context.vm.set_register(value.into(), iter_value);

        context
            .vm
            .frame_mut()
            .iterators
            .push(iterator.into_stored());

        Ok(())
    }
}

impl Operation for IteratorValue {
    const NAME: &'static str = "IteratorValue";
    const INSTRUCTION: &'static str = "INST - IteratorValue";
    const COST: u8 = 5;
}

/// `IteratorEntry` implements the Opcode Operation for `Opcode::IteratorEntry`
///
/// Operation:
///  - Gets the current value of the iterator record as `IteratorValue` does, or, for a built-in
///    entry that no array was made for, its key and value when destructuring the array would run
///    no user code.
///
/// Registers (out):
///  - key: `JsValue`, the key of the entry, or the value `IteratorValue` gets.
///  - value: `JsValue`, the value of the entry; untouched unless `fast`.
///  - fast: `bool`, whether `key` and `value` are the two halves of the entry.
#[derive(Debug, Clone, Copy)]
pub(crate) struct IteratorEntry;

impl IteratorEntry {
    #[inline(always)]
    pub(crate) fn operation(
        (key, value, fast): (RegisterOperand, RegisterOperand, RegisterOperand),
        context: &mut Context,
    ) -> JsResult<()> {
        let raw_entry = context
            .vm
            .frame()
            .iterators
            .last()
            .and_then(StoredIteratorRecord::unboxed_raw_entry);
        if let Some((k_raw, v_raw)) = raw_entry
            && entry_destructuring_is_unobservable(context)
        {
            context
                .vm
                .set_register_raw(key.into(), crate::heap::TracedValue::clone_from_raw(k_raw));
            context.vm.set_register_raw(
                value.into(),
                crate::heap::TracedValue::clone_from_raw(v_raw),
            );
            context
                .vm
                .set_register_raw(fast.into(), crate::heap::TracedValue::from_bool(true));
            return Ok(());
        }
        let step = context
            .vm
            .frame()
            .iterators
            .last()
            .and_then(StoredIteratorRecord::unboxed_step);
        if let Some(Step::Entry(entry_key, entry_value)) = step
            && entry_destructuring_is_unobservable(context)
        {
            context.vm.set_register(key.into(), entry_key);
            context.vm.set_register(value.into(), entry_value);
            context.vm.set_register(fast.into(), true.into());
            return Ok(());
        }

        IteratorValue::operation(key, context)?;
        context.vm.set_register(fast.into(), false.into());
        Ok(())
    }
}

impl Operation for IteratorEntry {
    const NAME: &'static str = "IteratorEntry";
    const INSTRUCTION: &'static str = "INST - IteratorEntry";
    const COST: u8 = 6;
}

/// `IteratorDone` implements the Opcode Operation for `Opcode::IteratorDone`
///
/// Operation:
///  - Returns `true` if the current iterator is done, or `false` otherwise
#[derive(Debug, Clone, Copy)]
pub(crate) struct IteratorDone;

impl IteratorDone {
    #[inline(always)]
    pub(crate) fn operation(done: RegisterOperand, context: &mut Context) {
        let value = context
            .vm
            .frame()
            .iterators
            .last()
            .expect("iterator on the call frame must exist")
            .done();
        context.vm.set_register(done.into(), value.into());
    }
}

impl Operation for IteratorDone {
    const NAME: &'static str = "IteratorDone";
    const INSTRUCTION: &'static str = "INST - IteratorDone";
    const COST: u8 = 3;
}

/// `IteratorReturn` implements the Opcode Operation for `Opcode::IteratorReturn`
///
/// Operation:
///  - Calls `return` on the current iterator and returns the result.
#[derive(Debug, Clone, Copy)]
pub(crate) struct IteratorReturn;

impl IteratorReturn {
    #[inline(always)]
    pub(crate) fn operation(
        (value, called): (RegisterOperand, RegisterOperand),
        context: &mut Context,
    ) -> JsResult<()> {
        let Some(stored) = context.vm.frame_mut().iterators.pop() else {
            context.vm.set_register(called.into(), false.into());
            return Ok(());
        };

        if stored.done()
            || (stored.is_inline_array()
                && context.protectors().is_intact(ProtectorKind::ArrayIterator))
        {
            context.vm.set_register(called.into(), false.into());
            return Ok(());
        }

        let record = stored.into_rooted_with_context(context);

        let Some(ret) = record
            .iterator()
            .get_method(js_string!("return"), context)?
        else {
            context.vm.set_register(called.into(), false.into());
            return Ok(());
        };

        let old_return_value = context.vm.get_return_value();

        let return_value = ret.call(&record.iterator().into(), &[], context)?;

        context.vm.set_return_value(old_return_value);

        context.vm.set_register(value.into(), return_value);
        context.vm.set_register(called.into(), true.into());

        Ok(())
    }
}

impl Operation for IteratorReturn {
    const NAME: &'static str = "IteratorReturn";
    const INSTRUCTION: &'static str = "INST - IteratorReturn";
    const COST: u8 = 8;
}

/// `IteratorToArray` implements the Opcode Operation for `Opcode::IteratorToArray`
///
/// Operation:
///  - Consume the iterator and construct and array with all the values.
#[derive(Debug, Clone, Copy)]
pub(crate) struct IteratorToArray;

impl IteratorToArray {
    #[inline(always)]
    pub(crate) fn operation(array: RegisterOperand, context: &mut Context) -> JsResult<()> {
        let mut iterator = context
            .vm
            .frame_mut()
            .iterators
            .pop()
            .expect("iterator on the call frame must exist")
            .into_rooted_with_context(context);

        let mut values = Vec::new();

        loop {
            let done = match iterator.step(context) {
                Ok(done) => done,
                Err(err) => {
                    context
                        .vm
                        .frame_mut()
                        .iterators
                        .push(iterator.into_stored());
                    return Err(err);
                }
            };

            if done {
                break;
            }

            match iterator.value(context) {
                Ok(value) => values.push(value),
                Err(err) => {
                    context
                        .vm
                        .frame_mut()
                        .iterators
                        .push(iterator.into_stored());
                    return Err(err);
                }
            }
        }

        context
            .vm
            .frame_mut()
            .iterators
            .push(iterator.into_stored());
        let result = Array::create_array_from_list(values, context);
        context.vm.set_register(array.into(), result.into());
        Ok(())
    }
}

impl Operation for IteratorToArray {
    const NAME: &'static str = "IteratorToArray";
    const INSTRUCTION: &'static str = "INST - IteratorToArray";
    const COST: u8 = 8;
}

/// `IteratorStackEmpty` implements the Opcode Operation for `Opcode::IteratorStackEmpty`
///
/// Operation:
/// - Store `true` in dst if the iterator stack is empty.
#[derive(Debug, Clone, Copy)]
pub(crate) struct IteratorStackEmpty;

impl IteratorStackEmpty {
    #[inline(always)]
    pub(crate) fn operation(empty: RegisterOperand, context: &mut Context) {
        let is_empty = context.vm.frame().iterators.is_empty();
        context.vm.set_register(empty.into(), is_empty.into());
    }
}

impl Operation for IteratorStackEmpty {
    const NAME: &'static str = "IteratorStackEmpty";
    const INSTRUCTION: &'static str = "INST - IteratorStackEmpty";
    const COST: u8 = 1;
}

/// `CreateIteratorResult` implements the Opcode Operation for `Opcode::CreateIteratorResult`
///
/// Operation:
/// -  Creates a new iterator result object
#[derive(Debug, Clone, Copy)]
pub(crate) struct CreateIteratorResult;

impl CreateIteratorResult {
    #[inline(always)]
    pub(crate) fn operation((value, done): (RegisterOperand, IndexOperand), context: &mut Context) {
        let done = u32::from(done) != 0;
        let val = context.vm.take_register(value.into());
        let result = create_iter_result_object(val, done, context);
        context.vm.set_register(value.into(), result);
    }
}

impl Operation for CreateIteratorResult {
    const NAME: &'static str = "CreateIteratorResult";
    const INSTRUCTION: &'static str = "INST - CreateIteratorResult";
    const COST: u8 = 3;
}
