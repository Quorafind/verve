use std::cell::Cell;

use boa_heap::Trace;

use boa_core::{
    Context, JsObject, JsValue,
    builtins::iterable::{IteratorRecord, StoredIteratorRecord, get_iterator_flattenable},
    heap::HeapObj,
    native_function::{CoroutineBranch, CoroutineState, NativeCoroutine},
    object::JsFunction,
    vm::CompletionRecord,
};

enum ActiveFlatMap {
    Mapping {
        iterated: IteratorRecord,
        mapper: JsObject,
        counter: u64,
    },
    Yielding {
        iterated: IteratorRecord,
        inner_iterator: IteratorRecord,
        mapper: JsObject,
        counter: u64,
    },
}

/// [`Iterator.prototype.flatMap(mapper)`][spec]
///
/// Maps all values of the underlying iterator with `mapper`, flattening
/// inner iterable values into a single stream of values.
///
/// [spec]: https://tc39.es/ecma262/#sec-iterator.prototype.flatmap
#[derive(Trace, Default)]
pub(crate) enum FlatMap {
    #[default]
    Completed,
    Mapping {
        iterated: StoredIteratorRecord,
        mapper: HeapObj,
        counter: u64,
    },
    Yielding {
        iterated: StoredIteratorRecord,
        inner_iterator: StoredIteratorRecord,
        mapper: HeapObj,
        counter: u64,
    },
}

impl FlatMap {
    fn into_active(self) -> Option<ActiveFlatMap> {
        match self {
            Self::Completed => None,
            Self::Mapping {
                iterated,
                mapper,
                counter,
            } => Some(ActiveFlatMap::Mapping {
                iterated: iterated.into_rooted(),
                mapper: mapper.into_js_object(),
                counter,
            }),
            Self::Yielding {
                iterated,
                inner_iterator,
                mapper,
                counter,
            } => Some(ActiveFlatMap::Yielding {
                iterated: iterated.into_rooted(),
                inner_iterator: inner_iterator.into_rooted(),
                mapper: mapper.into_js_object(),
                counter,
            }),
        }
    }

    fn handle_resume(
        active: &ActiveFlatMap,
        completion: CompletionRecord,
        context: &mut Context,
    ) -> CoroutineState {
        match active {
            ActiveFlatMap::Mapping { iterated, .. } => {
                iterated.if_abrupt_close_iterator(completion, context)
            }
            // b. If completion is an abrupt completion, then
            ActiveFlatMap::Yielding {
                iterated,
                inner_iterator,
                ..
            } => {
                let completion = match completion {
                    CompletionRecord::Normal(val) => return CoroutineState::Continue(val),
                    CompletionRecord::Return(val) => Ok(val),
                    CompletionRecord::Throw(err) => Err(err),
                };

                // i. Let backupCompletion be Completion(IteratorClose(innerIterator, completion)).
                // ii. IfAbruptCloseIterator(backupCompletion, iterated).
                if_abrupt_close_iterator!(
                    inner_iterator.close(completion.clone(), context),
                    iterated,
                    context
                );

                // iii. Return ? IteratorClose(iterated, completion).
                CoroutineState::Break(iterated.close(completion, context).map(|_| ()))
            }
        }
    }

    fn step(
        completion: CompletionRecord,
        state: &Cell<Self>,
        context: &mut Context,
    ) -> CoroutineState {
        let Some(mut active) = state.take().into_active() else {
            return CoroutineState::Break(Ok(()));
        };

        Self::handle_resume(&active, completion, context)?;

        loop {
            match active {
                ActiveFlatMap::Mapping {
                    mut iterated,
                    mapper,
                    counter,
                } => {
                    let Some(value) = iterated.step_value(context).branch()? else {
                        return CoroutineState::Break(Ok(()));
                    };

                    let mapped_value = if_abrupt_close_iterator!(
                        mapper.call(&JsValue::undefined(), &[value, counter.into()], context),
                        iterated,
                        context
                    );

                    let inner_iterator = if_abrupt_close_iterator!(
                        get_iterator_flattenable(&mapped_value, false, context),
                        iterated,
                        context
                    );

                    active = ActiveFlatMap::Yielding {
                        iterated,
                        inner_iterator,
                        mapper,
                        counter,
                    };
                }
                // viii. Repeat, while innerAlive is true,
                ActiveFlatMap::Yielding {
                    iterated,
                    mut inner_iterator,
                    mapper,
                    counter,
                } => {
                    // 1. Let innerValue be Completion(IteratorStepValue(innerIterator)).
                    // 2. IfAbruptCloseIterator(innerValue, iterated).
                    match if_abrupt_close_iterator!(
                        inner_iterator.step_value(context),
                        iterated,
                        context
                    ) {
                        Some(inner_value) => {
                            state.set(Self::Yielding {
                                iterated: iterated.into_stored(),
                                inner_iterator: inner_iterator.into_stored(),
                                mapper: HeapObj::from_js_object(mapper),
                                counter,
                            });
                            return CoroutineState::Continue(inner_value);
                        }
                        // 3. If innerValue is done, then
                        None => {
                            // a. Set innerAlive to false.
                            active = ActiveFlatMap::Mapping {
                                iterated,
                                mapper,
                                // ix. Set counter to counter + 1.
                                counter: counter + 1,
                            };
                        }
                    }
                }
            }
        }
    }

    #[allow(
        clippy::new_ret_no_self,
        reason = "slightly cleaner to have this be a `new` method"
    )]
    pub(crate) fn new(iterated: IteratorRecord, mapper: JsFunction) -> NativeCoroutine {
        // 6. Let closure be a new Abstract Closure with no parameters that captures
        //    iterated and mapper and performs the following steps when called:
        NativeCoroutine::from_copy_closure_with_captures(
            Self::step,
            Cell::new(Self::Mapping {
                iterated: iterated.into_stored(),
                mapper: HeapObj::from_js_object(mapper.into()),
                counter: 0,
            }),
        )
    }
}
