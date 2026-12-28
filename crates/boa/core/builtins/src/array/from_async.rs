use boa_heap::Trace;

use super::Array;
use boa_core::builtins::iterable::{AsyncFromSyncIterator, IteratorRecord, StoredIteratorRecord};
use boa_core::builtins::promise::{ResolvingFunctions, StoredResolvingFunctions};
use boa_core::error::{PanicError, StoredError};
use boa_core::heap::{HeapObj, HeapVal};
use boa_core::native_function::{CoroutineBranch, CoroutineState, NativeCoroutine};
use boa_core::object::{JsFunction, JsObject, JsPromise};
use boa_core::vm::CompletionRecord;
use boa_core::{
    Context, JsArgs, JsError, JsExpect, JsNativeError, JsResult, JsSymbol, JsValue, js_string,
};
use std::cell::Cell;

impl Array {
    /// [`Array.fromAsync ( asyncItems [ , mapfn [ , thisArg ] ] )`][spec]
    ///
    /// The `Array.fromAsync()` static method creates a new,
    /// shallow-copied Array instance from a list or iterator of Promise-like values.
    ///
    /// More information:
    ///  - [ECMAScript reference][spec]
    ///
    /// [spec]: https://tc39.es/proposal-array-from-async/#sec-array.fromAsync
    #[allow(clippy::unnecessary_wraps)]
    pub(crate) fn from_async(
        this: &JsValue,
        args: &[JsValue],
        context: &mut Context,
    ) -> JsResult<JsValue> {
        // 1. Let C be the this value.
        // 2. Let promiseCapability be ! NewPromiseCapability(%Promise%).
        let (promise, resolvers) = JsPromise::new_pending(context);

        let async_items = args.get_or_undefined(0);
        let mapfn = args.get_or_undefined(1);
        let this_arg = args.get_or_undefined(2).clone();

        // 3. Let fromAsyncClosure be a new Abstract Closure with no parameters that captures C, mapfn, and thisArg and
        //    performs the following steps when called:
        // 4. Perform AsyncFunctionStart(promiseCapability, fromAsyncClosure).
        let result = from_async_body(this, async_items, mapfn, this_arg, &resolvers, context);

        // i. Assert: result is a throw completion.
        if let Err(err) = result {
            // ii. Perform ! Call(promiseCapability.[[Reject]], undefined, « result.[[Value]] »).
            resolvers
                .reject
                .call(&JsValue::undefined(), &[err.into_opaque(context)?], context)
                .js_expect("resolving functions cannot fail")?;
        }

        // 5. Return promiseCapability.[[Promise]].
        Ok(promise.into())
    }
}

fn from_async_body(
    this: &JsValue,
    async_items: &JsValue,
    mapfn: &JsValue,
    this_arg: JsValue,
    resolvers: &ResolvingFunctions,
    context: &mut Context,
) -> JsResult<()> {
    // a. If mapfn is undefined, let mapping be false.
    let mapfn = if mapfn.is_undefined() {
        None
    } else {
        // b. Else,
        //     i. If IsCallable(mapfn) is false, throw a TypeError exception.
        let Some(callable) = mapfn.as_callable() else {
            return Err(JsNativeError::typ()
                .with_message("Array.fromAsync: mapping function must be callable")
                .into());
        };
        //     ii. Let mapping be true.
        Some(callable)
    };

    let global = RootedGlobalState {
        mapfn,
        this_arg,
        resolvers: resolvers.clone(),
    };

    // c. Let usingAsyncIterator be ? GetMethod(asyncItems, @@asyncIterator).
    // d. If usingAsyncIterator is undefined, then
    //     i. Let usingSyncIterator be ? GetMethod(asyncItems, @@iterator).
    // e. Let iteratorRecord be undefined.
    // f. If usingAsyncIterator is not undefined, then
    let iterator_record =
        if let Some(method) = async_items.get_method(JsSymbol::async_iterator(), context)? {
            // i. Set iteratorRecord to ? GetIterator(asyncItems, async, usingAsyncIterator).
            async_items.get_iterator_from_method(&method, context)?
        }
        // g. Else if usingSyncIterator is not undefined, then
        else if let Some(method) = async_items.get_method(JsSymbol::iterator(), context)? {
            // i. Set iteratorRecord to ? CreateAsyncFromSyncIterator(GetIterator(asyncItems, sync, usingSyncIterator)).
            AsyncFromSyncIterator::create(
                async_items.get_iterator_from_method(&method, context)?,
                context,
            )
        }
        // i. Else,
        else {
            return start_from_array_like(this, async_items, global, context);
        };

    start_from_async_iterator(this, iterator_record, global, context)
}

fn start_from_async_iterator(
    this: &JsValue,
    iterator_record: IteratorRecord,
    global: RootedGlobalState,
    context: &mut Context,
) -> JsResult<()> {
    // h. If iteratorRecord is not undefined, then
    // i. If IsConstructor(C) is true, then
    let a = if let Some(c) = this.as_constructor() {
        // 1. Let A be ? Construct(C).
        c.construct(&[], None, context)?
    }
    // ii. Else,
    else {
        // 1. Let A be ! ArrayCreate(0).
        Array::array_create(0, None, context)?
    };

    let state = ActiveAsyncIterator::LoopStart {
        // vi. Let k be 0.
        k: 0,
        a,
        iterator_record,
    };

    // Try to run the coroutine once to see if it finishes early.
    // This avoids allocating a new coroutine that will immediately finish.
    match step_async_iterator(
        CompletionRecord::Normal(JsValue::undefined()),
        &global,
        state,
        context,
    ) {
        StepResult::Yield { value, next } => {
            let promise = JsPromise::resolve(value, context)?;
            promise.await_native(
                NativeCoroutine::from_copy_closure_with_captures(
                    from_async_iterator,
                    (global.into_stored(), Cell::new(Some(next.into_stored()))),
                ),
                context,
            );
            Ok(())
        }
        StepResult::Done(res) => res,
    }
}

fn start_from_array_like(
    this: &JsValue,
    async_items: &JsValue,
    global: RootedGlobalState,
    context: &mut Context,
) -> JsResult<()> {
    // i. NOTE: asyncItems is neither an AsyncIterable nor an Iterable so assume it is an array-like object.
    // ii. Let arrayLike be ! ToObject(asyncItems).
    let array_like = async_items.to_object(context)?;

    // iii. Let len be ? LengthOfArrayLike(arrayLike).
    let len = array_like.length_of_array_like(context)?;
    // iv. If IsConstructor(C) is true, then
    let a = if let Some(c) = this.as_constructor() {
        // 1. Let A be ? Construct(C, « 𝔽(len) »).
        c.construct(&[len.into()], None, context)?
    }
    // v. Else,
    else {
        // 1. Let A be ? ArrayCreate(len).
        Array::array_create(len, None, context)?
    };

    let state = ActiveArrayLike::LoopStart {
        array_like,
        a,
        len,
        // iii. Let k be 0.
        k: 0,
    };

    // Try to run the coroutine once to see if it finishes early.
    // This avoids allocating a new coroutine that will immediately finish.
    match step_array_like(
        CompletionRecord::Normal(JsValue::undefined()),
        &global,
        state,
        context,
    ) {
        StepResult::Yield { value, next } => {
            let promise = JsPromise::resolve(value, context)?;
            promise.await_native(
                NativeCoroutine::from_copy_closure_with_captures(
                    from_array_like,
                    (global.into_stored(), Cell::new(Some(next.into_stored()))),
                ),
                context,
            );
            Ok(())
        }
        StepResult::Done(res) => res,
    }
}

struct RootedGlobalState {
    mapfn: Option<JsObject>,
    this_arg: JsValue,
    resolvers: ResolvingFunctions,
}

impl RootedGlobalState {
    fn into_stored(self) -> GlobalState {
        GlobalState {
            mapfn: self.mapfn.map(HeapObj::from_js_object),
            this_arg: HeapVal::from_js_value(self.this_arg),
            resolvers: StoredResolvingFunctions::from_resolving_functions(self.resolvers),
        }
    }
}

#[derive(Trace)]
struct GlobalState {
    mapfn: Option<HeapObj>,
    this_arg: HeapVal,
    resolvers: StoredResolvingFunctions,
}

impl GlobalState {
    fn to_rooted(&self) -> RootedGlobalState {
        RootedGlobalState {
            mapfn: self.mapfn.as_ref().map(HeapObj::to_js_object),
            this_arg: self.this_arg.to_js_value(),
            resolvers: ResolvingFunctions {
                resolve: JsFunction::from_object_unchecked(self.resolvers.resolve()),
                reject: JsFunction::from_object_unchecked(self.resolvers.reject()),
            },
        }
    }
}

enum StepResult<S> {
    Yield { value: JsValue, next: S },
    Done(JsResult<()>),
}

fn finish_coroutine_done(
    res: JsResult<()>,
    global: &RootedGlobalState,
    context: &mut Context,
) -> CoroutineState {
    match res {
        Ok(()) => CoroutineState::Break(Ok(())),
        // i. Assert: result is a throw completion.
        // ii. Perform ! Call(promiseCapability.[[Reject]], undefined, « result.[[Value]] »).
        Err(err) => {
            global
                .resolvers
                .reject
                .call(
                    &JsValue::undefined(),
                    &[err.into_opaque(context).branch()?],
                    context,
                )
                .js_expect("resolving functions cannot fail")
                .branch()?;
            CoroutineState::Break(Ok(()))
        }
    }
}

#[derive(Trace)]
enum AsyncIteratorStateMachine {
    LoopStart {
        a: HeapObj,
        k: u64,
        iterator_record: StoredIteratorRecord,
    },
    LoopContinue {
        a: HeapObj,
        k: u64,
        iterator_record: StoredIteratorRecord,
    },
    LoopEnd {
        a: HeapObj,
        k: u64,
        iterator_record: StoredIteratorRecord,
        mapped_value: Option<Result<HeapVal, StoredError>>,
    },
    AsyncIteratorCloseStart {
        err: StoredError,
        iterator: HeapObj,
    },
    AsyncIteratorCloseEnd {
        err: StoredError,
    },
}

enum ActiveAsyncIterator {
    LoopStart {
        a: JsObject,
        k: u64,
        iterator_record: IteratorRecord,
    },
    LoopContinue {
        a: JsObject,
        k: u64,
        iterator_record: IteratorRecord,
    },
    LoopEnd {
        a: JsObject,
        k: u64,
        iterator_record: IteratorRecord,
        mapped_value: Option<JsResult<JsValue>>,
    },
    AsyncIteratorCloseStart {
        err: JsError,
        iterator: JsObject,
    },
    AsyncIteratorCloseEnd {
        err: JsError,
    },
}

impl AsyncIteratorStateMachine {
    fn into_rooted(self) -> ActiveAsyncIterator {
        match self {
            Self::LoopStart {
                a,
                k,
                iterator_record,
            } => ActiveAsyncIterator::LoopStart {
                a: a.into_js_object(),
                k,
                iterator_record: iterator_record.into_rooted(),
            },
            Self::LoopContinue {
                a,
                k,
                iterator_record,
            } => ActiveAsyncIterator::LoopContinue {
                a: a.into_js_object(),
                k,
                iterator_record: iterator_record.into_rooted(),
            },
            Self::LoopEnd {
                a,
                k,
                iterator_record,
                mapped_value,
            } => ActiveAsyncIterator::LoopEnd {
                a: a.into_js_object(),
                k,
                iterator_record: iterator_record.into_rooted(),
                mapped_value: mapped_value.map(|res| {
                    res.map(HeapVal::into_js_value)
                        .map_err(StoredError::into_js_error)
                }),
            },
            Self::AsyncIteratorCloseStart { err, iterator } => {
                ActiveAsyncIterator::AsyncIteratorCloseStart {
                    err: err.into_js_error(),
                    iterator: iterator.into_js_object(),
                }
            }
            Self::AsyncIteratorCloseEnd { err } => ActiveAsyncIterator::AsyncIteratorCloseEnd {
                err: err.into_js_error(),
            },
        }
    }
}

impl ActiveAsyncIterator {
    fn into_stored(self) -> AsyncIteratorStateMachine {
        match self {
            Self::LoopStart {
                a,
                k,
                iterator_record,
            } => AsyncIteratorStateMachine::LoopStart {
                a: HeapObj::from_js_object(a),
                k,
                iterator_record: iterator_record.into_stored(),
            },
            Self::LoopContinue {
                a,
                k,
                iterator_record,
            } => AsyncIteratorStateMachine::LoopContinue {
                a: HeapObj::from_js_object(a),
                k,
                iterator_record: iterator_record.into_stored(),
            },
            Self::LoopEnd {
                a,
                k,
                iterator_record,
                mapped_value,
            } => AsyncIteratorStateMachine::LoopEnd {
                a: HeapObj::from_js_object(a),
                k,
                iterator_record: iterator_record.into_stored(),
                mapped_value: mapped_value.map(|res| {
                    res.map(HeapVal::from_js_value)
                        .map_err(StoredError::from_js_error)
                }),
            },
            Self::AsyncIteratorCloseStart { err, iterator } => {
                AsyncIteratorStateMachine::AsyncIteratorCloseStart {
                    err: StoredError::from_js_error(err),
                    iterator: HeapObj::from_js_object(iterator),
                }
            }
            Self::AsyncIteratorCloseEnd { err } => {
                AsyncIteratorStateMachine::AsyncIteratorCloseEnd {
                    err: StoredError::from_js_error(err),
                }
            }
        }
    }
}

/// Part of [`Array.fromAsync ( asyncItems [ , mapfn [ , thisArg ] ] )`](https://tc39.es/proposal-array-from-async/#sec-array.fromAsync).
fn from_async_iterator(
    result: CompletionRecord,
    (global_state, state_machine): &(GlobalState, Cell<Option<AsyncIteratorStateMachine>>),
    context: &mut Context,
) -> CoroutineState {
    let Some(sm) = state_machine
        .take()
        .map(AsyncIteratorStateMachine::into_rooted)
    else {
        return CoroutineState::Break(Ok(()));
    };
    let global = global_state.to_rooted();

    match step_async_iterator(result, &global, sm, context) {
        StepResult::Yield { value, next } => {
            state_machine.set(Some(next.into_stored()));
            CoroutineState::Continue(value)
        }
        StepResult::Done(res) => finish_coroutine_done(res, &global, context),
    }
}

fn step_async_iterator(
    mut result: CompletionRecord,
    global: &RootedGlobalState,
    mut sm: ActiveAsyncIterator,
    context: &mut Context,
) -> StepResult<ActiveAsyncIterator> {
    // iv. Repeat,
    loop {
        match sm {
            ActiveAsyncIterator::LoopStart {
                a,
                k,
                iterator_record,
            } => match step_async_iterator_start(a, k, iterator_record, context) {
                ContinueOutcome::Next(next) => sm = next,
                ContinueOutcome::Step(step) => return step,
            },
            ActiveAsyncIterator::LoopContinue {
                a,
                k,
                iterator_record,
            } => {
                let awaited =
                    std::mem::replace(&mut result, CompletionRecord::Normal(JsValue::undefined()));
                match step_async_iterator_continue(awaited, global, a, k, iterator_record, context)
                {
                    ContinueOutcome::Next(next) => sm = next,
                    ContinueOutcome::Step(step) => return step,
                }
            }
            ActiveAsyncIterator::LoopEnd {
                a,
                k,
                iterator_record,
                mapped_value,
            } => {
                let awaited =
                    std::mem::replace(&mut result, CompletionRecord::Normal(JsValue::undefined()));
                match step_async_iterator_end(awaited, a, k, iterator_record, mapped_value, context)
                {
                    ContinueOutcome::Next(next) => sm = next,
                    ContinueOutcome::Step(step) => return step,
                }
            }
            // AsyncIteratorClose ( iteratorRecord, completion )
            // https://tc39.es/ecma262/#sec-asynciteratorclose
            // Simplified for only error completions.
            ActiveAsyncIterator::AsyncIteratorCloseStart { err, iterator } => {
                let Ok(Some(ret)) = iterator.get_method(js_string!("return"), context) else {
                    return StepResult::Done(Err(err));
                };

                let Ok(value) = ret.call(&iterator.into(), &[], context) else {
                    return StepResult::Done(Err(err));
                };

                return StepResult::Yield {
                    value,
                    next: ActiveAsyncIterator::AsyncIteratorCloseEnd { err },
                };
            }
            ActiveAsyncIterator::AsyncIteratorCloseEnd { err } => {
                // Awaited `innerResult.[[Value]]`.
                // Only need to return the original error.
                return StepResult::Done(Err(err));
            }
        }
    }
}

fn step_async_iterator_start(
    a: JsObject,
    k: u64,
    iterator_record: IteratorRecord,
    context: &mut Context,
) -> ContinueOutcome<ActiveAsyncIterator> {
    // Inverted conditional makes for simpler code.
    if k < 2u64.pow(53) - 1 {
        // 2. Let Pk be ! ToString(𝔽(k)).
        // 3. Let nextResult be ? Call(iteratorRecord.[[NextMethod]], iteratorRecord.[[Iterator]]).
        let next_result = match iterator_record.next_method().call(
            &iterator_record.iterator().into(),
            &[],
            context,
        ) {
            Ok(val) => val,
            Err(err) => return ContinueOutcome::Step(StepResult::Done(Err(err))),
        };

        // 4. Set nextResult to ? Await(nextResult).
        return ContinueOutcome::Step(StepResult::Yield {
            value: next_result,
            next: ActiveAsyncIterator::LoopContinue {
                a,
                k,
                iterator_record,
            },
        });
    }

    // 1. If k ≥ 2**53 - 1, then
    // a. Let error be ThrowCompletion(a newly created TypeError object).
    // b. Return ? AsyncIteratorClose(iteratorRecord, error).
    ContinueOutcome::Next(ActiveAsyncIterator::AsyncIteratorCloseStart {
        err: JsNativeError::typ()
            .with_message(
                "Array.fromAsync: \
                            reached the maximum number of elements in an array \
                            (2^53 - 1)",
            )
            .into(),
        iterator: iterator_record.iterator(),
    })
}

enum ContinueOutcome<S> {
    Next(S),
    Step(StepResult<S>),
}

fn step_async_iterator_continue(
    awaited: CompletionRecord,
    global: &RootedGlobalState,
    a: JsObject,
    k: u64,
    mut iterator_record: IteratorRecord,
    context: &mut Context,
) -> ContinueOutcome<ActiveAsyncIterator> {
    let next_result = match awaited {
        CompletionRecord::Normal(val) => val,
        CompletionRecord::Return(_) => return ContinueOutcome::Step(StepResult::Done(Ok(()))),
        CompletionRecord::Throw(err) => return ContinueOutcome::Step(StepResult::Done(Err(err))),
    };

    // 5. If nextResult is not an Object, throw a TypeError exception.
    // Implicit on the call to `update_result`.
    if let Err(err) = iterator_record.update_result(next_result, context) {
        return ContinueOutcome::Step(StepResult::Done(Err(err)));
    }

    // 6. Let done be ? IteratorComplete(nextResult).
    // 7. If done is true,
    if iterator_record.done() {
        // a. Perform ? Set(A, "length", 𝔽(k), true).
        if let Err(err) = a.set(js_string!("length"), k, true, context) {
            return ContinueOutcome::Step(StepResult::Done(Err(err)));
        }

        // b. Return Completion Record { [[Type]]: return, [[Value]]: A, [[Target]]: empty }.
        let resolve_res = global
            .resolvers
            .resolve
            .call(&JsValue::undefined(), &[a.into()], context)
            .js_expect("resolving functions cannot fail")
            .map(|_| ())
            .map_err(JsError::from);
        return ContinueOutcome::Step(StepResult::Done(resolve_res));
    }

    // 8. Let nextValue be ? IteratorValue(nextResult).
    let next_value = match iterator_record.value(context) {
        Ok(val) => val,
        Err(err) => return ContinueOutcome::Step(StepResult::Done(Err(err))),
    };

    // 9. If mapping is true, then
    if let Some(mapfn) = &global.mapfn {
        // a. Let mappedValue be Call(mapfn, thisArg, « nextValue, 𝔽(k) »).
        // b. IfAbruptCloseAsyncIterator(mappedValue, iteratorRecord).
        return match mapfn.call(&global.this_arg, &[next_value, k.into()], context) {
            Err(err) => ContinueOutcome::Next(ActiveAsyncIterator::AsyncIteratorCloseStart {
                err,
                iterator: iterator_record.iterator(),
            }),
            // c. Set mappedValue to Await(mappedValue).
            Ok(value) => ContinueOutcome::Step(StepResult::Yield {
                value,
                next: ActiveAsyncIterator::LoopEnd {
                    a,
                    k,
                    iterator_record,
                    mapped_value: None,
                },
            }),
        };
    }

    // 10. Else, let mappedValue be nextValue.
    ContinueOutcome::Next(ActiveAsyncIterator::LoopEnd {
        a,
        k,
        iterator_record,
        mapped_value: Some(Ok(next_value)),
    })
}

fn step_async_iterator_end(
    awaited: CompletionRecord,
    a: JsObject,
    k: u64,
    iterator_record: IteratorRecord,
    mapped_value: Option<JsResult<JsValue>>,
    context: &mut Context,
) -> ContinueOutcome<ActiveAsyncIterator> {
    // Either awaited `mappedValue` or directly set `mappedValue` to `nextValue`.
    let result = match awaited {
        CompletionRecord::Normal(val) => Ok(val),
        CompletionRecord::Throw(err) => Err(err),
        CompletionRecord::Return(_) => {
            return ContinueOutcome::Step(StepResult::Done(Err(PanicError::new(
                "from_async_iterator cannot resume with a return completion",
            )
            .into())));
        }
    };

    // d. IfAbruptCloseAsyncIterator(mappedValue, iteratorRecord).
    let mapped_value = match mapped_value.unwrap_or(result) {
        Err(err) => {
            return ContinueOutcome::Next(ActiveAsyncIterator::AsyncIteratorCloseStart {
                err,
                iterator: iterator_record.iterator(),
            });
        }
        Ok(value) => value,
    };

    // 11. Let defineStatus be CreateDataPropertyOrThrow(A, Pk, mappedValue).
    if let Err(err) = a.create_data_property_or_throw(k, mapped_value, context) {
        // 12. If defineStatus is an abrupt completion, return ? AsyncIteratorClose(iteratorRecord, defineStatus).
        ContinueOutcome::Next(ActiveAsyncIterator::AsyncIteratorCloseStart {
            err,
            iterator: iterator_record.iterator(),
        })
    } else {
        ContinueOutcome::Next(ActiveAsyncIterator::LoopStart {
            a,
            // 13. Set k to k + 1.
            k: k + 1,
            iterator_record,
        })
    }
}

#[derive(Trace)]
#[allow(clippy::enum_variant_names)]
enum ArrayLikeStateMachine {
    LoopStart {
        array_like: HeapObj,
        a: HeapObj,
        len: u64,
        k: u64,
    },
    LoopContinue {
        array_like: HeapObj,
        a: HeapObj,
        len: u64,
        k: u64,
    },
    LoopEnd {
        array_like: HeapObj,
        a: HeapObj,
        len: u64,
        k: u64,
        mapped_value: Option<HeapVal>,
    },
}

#[allow(clippy::enum_variant_names)]
enum ActiveArrayLike {
    LoopStart {
        array_like: JsObject,
        a: JsObject,
        len: u64,
        k: u64,
    },
    LoopContinue {
        array_like: JsObject,
        a: JsObject,
        len: u64,
        k: u64,
    },
    LoopEnd {
        array_like: JsObject,
        a: JsObject,
        len: u64,
        k: u64,
        mapped_value: Option<JsValue>,
    },
}

impl ArrayLikeStateMachine {
    fn into_rooted(self) -> ActiveArrayLike {
        match self {
            Self::LoopStart {
                array_like,
                a,
                len,
                k,
            } => ActiveArrayLike::LoopStart {
                array_like: array_like.into_js_object(),
                a: a.into_js_object(),
                len,
                k,
            },
            Self::LoopContinue {
                array_like,
                a,
                len,
                k,
            } => ActiveArrayLike::LoopContinue {
                array_like: array_like.into_js_object(),
                a: a.into_js_object(),
                len,
                k,
            },
            Self::LoopEnd {
                array_like,
                a,
                len,
                k,
                mapped_value,
            } => ActiveArrayLike::LoopEnd {
                array_like: array_like.into_js_object(),
                a: a.into_js_object(),
                len,
                k,
                mapped_value: mapped_value.map(HeapVal::into_js_value),
            },
        }
    }
}

impl ActiveArrayLike {
    fn into_stored(self) -> ArrayLikeStateMachine {
        match self {
            Self::LoopStart {
                array_like,
                a,
                len,
                k,
            } => ArrayLikeStateMachine::LoopStart {
                array_like: HeapObj::from_js_object(array_like),
                a: HeapObj::from_js_object(a),
                len,
                k,
            },
            Self::LoopContinue {
                array_like,
                a,
                len,
                k,
            } => ArrayLikeStateMachine::LoopContinue {
                array_like: HeapObj::from_js_object(array_like),
                a: HeapObj::from_js_object(a),
                len,
                k,
            },
            Self::LoopEnd {
                array_like,
                a,
                len,
                k,
                mapped_value,
            } => ArrayLikeStateMachine::LoopEnd {
                array_like: HeapObj::from_js_object(array_like),
                a: HeapObj::from_js_object(a),
                len,
                k,
                mapped_value: mapped_value.map(HeapVal::from_js_value),
            },
        }
    }
}

/// Part of [`Array.fromAsync ( asyncItems [ , mapfn [ , thisArg ] ] )`](https://tc39.es/proposal-array-from-async/#sec-array.fromAsync).
fn from_array_like(
    result: CompletionRecord,
    (global_state, state_machine): &(GlobalState, Cell<Option<ArrayLikeStateMachine>>),
    context: &mut Context,
) -> CoroutineState {
    let Some(sm) = state_machine.take().map(ArrayLikeStateMachine::into_rooted) else {
        return CoroutineState::Break(Ok(()));
    };
    let global = global_state.to_rooted();

    match step_array_like(result, &global, sm, context) {
        StepResult::Yield { value, next } => {
            state_machine.set(Some(next.into_stored()));
            CoroutineState::Continue(value)
        }
        StepResult::Done(res) => finish_coroutine_done(res, &global, context),
    }
}

fn step_array_like(
    mut result: CompletionRecord,
    global: &RootedGlobalState,
    mut sm: ActiveArrayLike,
    context: &mut Context,
) -> StepResult<ActiveArrayLike> {
    loop {
        match sm {
            ActiveArrayLike::LoopStart {
                array_like,
                a,
                len,
                k,
            } => return step_array_like_start(global, array_like, a, len, k, context),
            ActiveArrayLike::LoopContinue {
                array_like,
                a,
                len,
                k,
            } => {
                let awaited =
                    std::mem::replace(&mut result, CompletionRecord::Normal(JsValue::undefined()));
                match step_array_like_continue(awaited, global, array_like, a, len, k, context) {
                    ContinueOutcome::Next(next) => sm = next,
                    ContinueOutcome::Step(step) => return step,
                }
            }
            ActiveArrayLike::LoopEnd {
                array_like,
                a,
                len,
                k,
                mapped_value,
            } => {
                // Either awaited `mappedValue` or directly set this from `kValue`.
                let awaited = match std::mem::replace(
                    &mut result,
                    CompletionRecord::Normal(JsValue::undefined()),
                ) {
                    CompletionRecord::Normal(val) => val,
                    CompletionRecord::Return(_) => return StepResult::Done(Ok(())),
                    CompletionRecord::Throw(err) => return StepResult::Done(Err(err)),
                };
                let mapped_value = mapped_value.unwrap_or(awaited);

                // 6. Perform ? CreateDataPropertyOrThrow(A, Pk, mappedValue).
                if let Err(err) = a.create_data_property_or_throw(k, mapped_value, context) {
                    return StepResult::Done(Err(err));
                }

                // 7. Set k to k + 1.
                sm = ActiveArrayLike::LoopStart {
                    array_like,
                    a,
                    len,
                    k: k + 1,
                };
            }
        }
    }
}

fn step_array_like_start(
    global: &RootedGlobalState,
    array_like: JsObject,
    a: JsObject,
    len: u64,
    k: u64,
    context: &mut Context,
) -> StepResult<ActiveArrayLike> {
    // vii. Repeat, while k < len,
    if k >= len {
        // viii. Perform ? Set(A, "length", 𝔽(len), true).
        if let Err(err) = a.set(js_string!("length"), len, true, context) {
            return StepResult::Done(Err(err));
        }

        // ix. Return Completion Record { [[Type]]: return, [[Value]]: A, [[Target]]: empty }.
        let resolve_res = global
            .resolvers
            .resolve
            .call(&JsValue::undefined(), &[a.into()], context)
            .js_expect("resolving functions cannot fail")
            .map(|_| ())
            .map_err(JsError::from);
        return StepResult::Done(resolve_res);
    }

    // 1. Let Pk be ! ToString(𝔽(k)).
    // 2. Let kValue be ? Get(arrayLike, Pk).
    let k_value = match array_like.get(k, context) {
        Ok(val) => val,
        Err(err) => return StepResult::Done(Err(err)),
    };

    // 3. Set kValue to ? Await(kValue).
    StepResult::Yield {
        value: k_value,
        next: ActiveArrayLike::LoopContinue {
            array_like,
            a,
            len,
            k,
        },
    }
}

fn step_array_like_continue(
    awaited: CompletionRecord,
    global: &RootedGlobalState,
    array_like: JsObject,
    a: JsObject,
    len: u64,
    k: u64,
    context: &mut Context,
) -> ContinueOutcome<ActiveArrayLike> {
    // Awaited kValue
    let k_value = match awaited {
        CompletionRecord::Normal(val) => val,
        CompletionRecord::Return(_) => return ContinueOutcome::Step(StepResult::Done(Ok(()))),
        CompletionRecord::Throw(err) => return ContinueOutcome::Step(StepResult::Done(Err(err))),
    };

    // 4. If mapping is true, then
    if let Some(mapfn) = &global.mapfn {
        // a. Let mappedValue be ? Call(mapfn, thisArg, « kValue, 𝔽(k) »).
        let mapped_value = match mapfn.call(&global.this_arg, &[k_value, k.into()], context) {
            Ok(val) => val,
            Err(err) => return ContinueOutcome::Step(StepResult::Done(Err(err))),
        };

        // b. Set mappedValue to ? Await(mappedValue).
        return ContinueOutcome::Step(StepResult::Yield {
            value: mapped_value,
            next: ActiveArrayLike::LoopEnd {
                array_like,
                a,
                len,
                k,
                mapped_value: None,
            },
        });
    }
    // 5. Else, let mappedValue be kValue.
    ContinueOutcome::Next(ActiveArrayLike::LoopEnd {
        array_like,
        a,
        len,
        k,
        mapped_value: Some(k_value),
    })
}
