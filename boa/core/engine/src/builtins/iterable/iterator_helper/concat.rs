use std::{cell::Cell, collections::VecDeque};

use boa_heap::Trace;

use crate::{
    Context, JsObject,
    builtins::iterable::{IteratorRecord, StoredIteratorRecord},
    heap::{HeapObj, HeapRefCell},
    js_error,
    native_function::{CoroutineBranch, CoroutineState, NativeCoroutine},
    object::JsFunction,
    vm::CompletionRecord,
};

use super::super::get_iterator_direct;

/// Stack-safe rooted record of an iterable and its open method for `Iterator.concat`.
pub(crate) struct IterableRecord {
    pub(crate) iterable: JsObject,
    pub(crate) open_method: JsObject,
}

impl IterableRecord {
    pub(crate) fn new(iterable: JsObject, open_method: JsFunction) -> Self {
        Self {
            iterable,
            open_method: open_method.into(),
        }
    }

    fn into_stored(self) -> StoredIterableRecord {
        StoredIterableRecord {
            iterable: HeapObj::from_js_object(self.iterable),
            open_method: HeapObj::from_js_object(self.open_method),
        }
    }
}

#[derive(Trace)]
struct StoredIterableRecord {
    iterable: HeapObj,
    open_method: HeapObj,
}

impl StoredIterableRecord {
    fn into_rooted(self) -> IterableRecord {
        IterableRecord {
            iterable: self.iterable.into_js_object(),
            open_method: self.open_method.into_js_object(),
        }
    }
}

enum ActiveConcat {
    OpeningNextIterable,
    Yielding(IteratorRecord),
}

/// [`Iterator.concat ( ...items )`][spec]
///
/// Concatenate a list of iterators.
///
/// [spec]: https://tc39.es/ecma262/#sec-iterator.concat
#[derive(Trace, Default)]
pub(crate) enum Concat {
    #[default]
    Completed,
    OpeningNextIterable,
    Yielding {
        current: StoredIteratorRecord,
    },
}

impl Concat {
    fn step(
        completion: CompletionRecord,
        (iterables, state): &(HeapRefCell<VecDeque<StoredIterableRecord>>, Cell<Self>),
        context: &mut Context,
    ) -> CoroutineState {
        let mut active = match state.take() {
            Self::Completed => return CoroutineState::Break(Ok(())),
            Self::OpeningNextIterable => {
                completion.branch()?;
                ActiveConcat::OpeningNextIterable
            }
            Self::Yielding { current } => {
                let current = current.into_rooted();
                // b. If completion is an abrupt completion, then
                //        i. Return ? IteratorClose(iteratorRecord, completion).
                current.if_abrupt_close_iterator(completion, context)?;
                ActiveConcat::Yielding(current)
            }
        };

        loop {
            match active {
                ActiveConcat::OpeningNextIterable => {
                    // a. For each Record iterable of iterables, do
                    let next = iterables
                        .borrow_mut()
                        .pop_front()
                        .map(StoredIterableRecord::into_rooted);
                    let Some(IterableRecord {
                        iterable,
                        open_method,
                    }) = next
                    else {
                        return CoroutineState::Break(Ok(()));
                    };

                    // i. Let iter be ? Call(iterable.[[OpenMethod]], iterable.[[Iterable]]).
                    let iter = open_method.call(&iterable.into(), &[], context).branch()?;
                    let Some(iter) = iter.as_object() else {
                        // ii. If iter is not an Object, throw a TypeError exception.
                        return CoroutineState::Break(Err(
                            js_error!(TypeError: "Iterator.concat: open method of iterable did not return an object"),
                        ));
                    };
                    // iii. Let iteratorRecord be ? GetIteratorDirect(iter).
                    let current = get_iterator_direct(&iter, context).branch()?;
                    active = ActiveConcat::Yielding(current);
                }
                // iv. Let innerAlive be true.
                // v. Repeat, while innerAlive is true,
                //        1. Let innerValue be ? IteratorStepValue(iteratorRecord).
                ActiveConcat::Yielding(mut current) => {
                    match current.step_value(context).branch()? {
                        // 3. Else,
                        Some(value) => {
                            state.set(Self::Yielding {
                                current: current.into_stored(),
                            });
                            // a. Let completion be Completion(Yield(innerValue)).
                            return CoroutineState::Continue(value);
                        }
                        // 2. If innerValue is done, then
                        //    a. Set innerAlive to false.
                        None => active = ActiveConcat::OpeningNextIterable,
                    }
                }
            }
        }
    }

    #[allow(
        clippy::new_ret_no_self,
        reason = "slightly cleaner to have this be a `new` method"
    )]
    pub(crate) fn new(iterables: VecDeque<IterableRecord>) -> NativeCoroutine {
        let stored_iterables: VecDeque<StoredIterableRecord> = iterables
            .into_iter()
            .map(IterableRecord::into_stored)
            .collect();
        // 3. Let closure be a new Abstract Closure with no parameters that captures
        //    iterables and performs the following steps when called:
        NativeCoroutine::from_copy_closure_with_captures(
            Self::step,
            (
                HeapRefCell::new(stored_iterables),
                Cell::new(Self::OpeningNextIterable),
            ),
        )
    }
}
