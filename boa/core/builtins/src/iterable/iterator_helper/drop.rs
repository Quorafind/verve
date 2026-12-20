use std::cell::Cell;

use boa_heap::Trace;

use boa_core::{
    builtins::iterable::{IteratorRecord, StoredIteratorRecord},
    native_function::{CoroutineBranch, CoroutineState, NativeCoroutine},
};

enum ActiveDrop {
    Dropping {
        limit: Option<u64>,
        iterated: IteratorRecord,
    },
    Yielding {
        iterated: IteratorRecord,
    },
}

/// [`Iterator.prototype.drop(limit)`][spec]
///
/// Drops `limit` values from the underlying iterator, then yields the rest.
///
/// [spec]: https://tc39.es/ecma262/#sec-iterator.prototype.drop
#[derive(Trace, Default)]
pub(crate) enum Drop {
    #[default]
    Completed,
    Dropping {
        limit: Option<u64>,
        iterated: StoredIteratorRecord,
    },
    Yielding {
        iterated: StoredIteratorRecord,
    },
}

impl Drop {
    #[allow(
        clippy::new_ret_no_self,
        reason = "slightly cleaner to have this be a `new` method"
    )]
    pub(crate) fn new(iterated: IteratorRecord, limit: Option<u64>) -> NativeCoroutine {
        // 10. Let closure be a new Abstract Closure with no parameters that
        //     captures iterated and integerLimit and performs the following steps
        //     when called:
        NativeCoroutine::from_copy_closure_with_captures(
            // a. Let remaining be integerLimit.
            // c. Repeat,
            |completion, state, context| {
                let mut active = match state.take() {
                    Self::Completed => return CoroutineState::Break(Ok(())),
                    Self::Dropping { limit, iterated } => {
                        let iterated = iterated.into_rooted();
                        // iv. IfAbruptCloseIterator(completion, iterated).
                        iterated.if_abrupt_close_iterator(completion, context)?;
                        ActiveDrop::Dropping { limit, iterated }
                    }
                    Self::Yielding { iterated } => {
                        let iterated = iterated.into_rooted();
                        // iv. IfAbruptCloseIterator(completion, iterated).
                        iterated.if_abrupt_close_iterator(completion, context)?;
                        ActiveDrop::Yielding { iterated }
                    }
                };

                loop {
                    match active {
                        ActiveDrop::Dropping {
                            limit: None,
                            mut iterated,
                        } => {
                            // ii. Let next be ? IteratorStep(iterated).
                            // iii. If next is done, return ReturnCompletion(undefined).
                            while !iterated.step(context).branch()? {}
                            return CoroutineState::Break(Ok(()));
                        }
                        ActiveDrop::Dropping {
                            limit: Some(mut limit),
                            mut iterated,
                        } => {
                            // b. Repeat, while remaining > 0,
                            // i. If remaining ≠ +∞, then
                            //    1. Set remaining to remaining - 1.
                            while let Some(next) = limit.checked_sub(1) {
                                limit = next;

                                // ii. Let next be ? IteratorStep(iterated).
                                // iii. If next is done, return ReturnCompletion(undefined).
                                if iterated.step(context).branch()? {
                                    return CoroutineState::Break(Ok(()));
                                }
                            }

                            active = ActiveDrop::Yielding { iterated };
                        }
                        ActiveDrop::Yielding { mut iterated } => {
                            // i. Let value be ? IteratorStepValue(iterated).
                            return match iterated.step_value(context).branch()? {
                                Some(value) => {
                                    state.set(Self::Yielding {
                                        iterated: iterated.into_stored(),
                                    });
                                    // iii. Let completion be Completion(Yield(value)).
                                    CoroutineState::Continue(value)
                                }
                                // ii. If value is done, return ReturnCompletion(undefined).
                                None => CoroutineState::Break(Ok(())),
                            };
                        }
                    }
                }
            },
            Cell::new(Self::Dropping {
                limit,
                iterated: iterated.into_stored(),
            }),
        )
    }
}
