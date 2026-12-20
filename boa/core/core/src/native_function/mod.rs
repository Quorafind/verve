//! Boa's wrappers for native Rust functions to be compatible with ECMAScript calls.
//!
//! [`NativeFunction`] is the main type of this module, providing APIs to create native callables
//! from native Rust functions and closures.

use std::cell::RefCell;

use boa_heap::{Trace, Visitor};
use boa_string::JsString;

use crate::job::NativeAsyncJob;
use crate::object::internal_methods::InternalMethodCallContext;
use crate::value::JsVariant;
use crate::{
    Context, JsNativeError, JsObject, JsResult, JsValue,
    builtins::{OrdinaryObject, function::ConstructorKind},
    context::intrinsics::StandardConstructors,
    object::{
        FunctionObjectBuilder, JsData, JsFunction, JsPromise,
        internal_methods::{
            CallValue, InternalObjectMethods, ORDINARY_INTERNAL_METHODS_BASE,
            get_prototype_from_constructor,
        },
    },
    realm::Realm,
};

mod continuation;
mod erased;

#[doc(hidden)]
pub use continuation::{CoroutineBranch, CoroutineState, NativeCoroutine};
pub(crate) use erased::DeferredBox;

/// The required signature for all native built-in function pointers.
///
/// # Arguments
///
/// - The first argument represents the `this` variable of every ECMAScript function.
///
/// - The second argument represents the list of all arguments passed to the function.
///
/// - The last argument is the engine [`Context`].
pub type NativeFunctionPointer = fn(&JsValue, &[JsValue], &mut Context) -> JsResult<JsValue>;

trait TraceableClosure: Trace {
    fn call(&self, this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue>;
}

#[derive(Trace)]
struct Closure<F, T>
where
    F: Fn(&JsValue, &[JsValue], &T, &mut Context) -> JsResult<JsValue>,
    T: Trace,
{
    // SAFETY: `NativeFunction`'s safe API ensures only `Copy` closures are stored; its unsafe API,
    // on the other hand, explains the invariants to hold in order for this to be safe, shifting
    // the responsibility to the caller.
    #[boa_heap(ignore)]
    f: F,
    captures: T,
}

impl<F, T> TraceableClosure for Closure<F, T>
where
    F: Fn(&JsValue, &[JsValue], &T, &mut Context) -> JsResult<JsValue>,
    T: Trace,
{
    fn call(&self, this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
        (self.f)(this, args, &self.captures, context)
    }
}

/// How ordinary `[[Call]]` (invocation without `new`) behaves on a native constructor.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum NativeCallBehavior {
    /// Standard ECMAScript built-in constructor: `[[Call]]` passes `undefined` as `this`.
    #[default]
    Default,
    /// Forward the caller's `this` argument verbatim during `[[Call]]` (for N-API callbacks and
    /// ES5-inheritable host classes such as Node's `EventEmitter` and `Readable`).
    ForwardThis,
    /// Reject `[[Call]]` with V8-style `TypeError: Class constructor <name> cannot be invoked without 'new'`.
    RejectClass,
    /// Reject `[[Call]]` with V8/Electron-style `Error: Requires constructor call`.
    RejectNative,
}

#[derive(Clone, Debug)]
/// The data of an object containing a `NativeFunction`.
pub struct NativeFunctionObject {
    /// The rust function.
    #[doc(hidden)]
    #[allow(missing_docs)]
    pub f: NativeFunction,

    /// JavaScript name of the function.
    pub(crate) name: JsString,

    /// The kind of the function constructor if it is a constructor.
    pub(crate) constructor: Option<ConstructorKind>,

    /// How ordinary `[[Call]]` behaves when `constructor.is_some()`.
    pub(crate) call_behavior: NativeCallBehavior,

    /// The [`Realm`] in which the function is defined, or `None` if the realm is uninitialized.
    pub(crate) realm: Option<Realm>,
}

impl Trace for NativeFunctionObject {
    #[inline]
    fn trace(&self, visitor: &mut Visitor) {
        self.f.trace(visitor);
        self.realm.trace(visitor);
    }
}

impl JsData for NativeFunctionObject {
    fn internal_methods(&self) -> &'static InternalObjectMethods {
        static FUNCTION: InternalObjectMethods = InternalObjectMethods {
            __call__: native_function_call,
            ..ORDINARY_INTERNAL_METHODS_BASE
        };

        static CONSTRUCTOR: InternalObjectMethods = InternalObjectMethods {
            __call__: native_function_call,
            __construct__: native_function_construct,
            ..ORDINARY_INTERNAL_METHODS_BASE
        };

        if self.constructor.is_some() {
            &CONSTRUCTOR
        } else {
            &FUNCTION
        }
    }
}

/// A callable Rust function that can be invoked by the engine.
///
/// `NativeFunction` functions are divided in two:
/// - Function pointers a.k.a common functions (see [`NativeFunctionPointer`]).
/// - Closure functions that can capture the current environment.
///
/// # Caveats
///
/// By limitations of the Rust language, the garbage collector currently cannot inspect closures
/// in order to trace their captured variables. This means that only [`Copy`] closures are 100% safe
/// to use. All other closures can also be stored in a `NativeFunction`, albeit by using an `unsafe`
/// API, but note that passing closures implicitly capturing traceable types could cause
/// **Undefined Behaviour**.
#[derive(Clone, Trace)]
pub struct NativeFunction {
    inner: Inner,
}

#[derive(Clone, Copy)]
struct FnPtr(NativeFunctionPointer);

#[derive(Clone, Trace)]
enum Inner {
    PointerFn(#[boa_heap(ignore)] FnPtr),
    Closure(DeferredBox<dyn TraceableClosure>),
}

impl std::fmt::Debug for NativeFunction {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NativeFunction").finish_non_exhaustive()
    }
}

impl NativeFunction {
    /// Creates a `NativeFunction` from a function pointer.
    #[inline]
    pub fn from_fn_ptr(function: NativeFunctionPointer) -> Self {
        Self {
            inner: Inner::PointerFn(FnPtr(function)),
        }
    }

    /// Creates a `NativeFunction` from a function returning a [`Future`]-like.
    ///
    /// The returned `NativeFunction` will return an ECMAScript `Promise` that will be fulfilled
    /// or rejected when the returned `Future` completes.
    ///
    /// If you only need to convert a `Future`-like into a [`JsPromise`], see
    /// [`JsPromise::from_async_fn`].
    ///
    /// # Examples
    ///
    /// ```
    /// # use std::cell::RefCell;
    /// # use boa_engine::{
    /// #   JsValue,
    /// #   Context,
    /// #   JsResult,
    /// #   NativeFunction,
    /// #   JsArgs,
    /// # };
    /// async fn test(
    ///     _this: &JsValue,
    ///     args: &[JsValue],
    ///     context: &RefCell<&mut Context>,
    /// ) -> JsResult<JsValue> {
    ///     let arg = args.get_or_undefined(0).clone();
    ///     std::future::ready(()).await;
    ///     let value = arg.to_u32(&mut context.borrow_mut())?;
    ///     Ok(JsValue::from(value * 2))
    /// }
    /// NativeFunction::from_async_fn(test);
    /// ```
    pub fn from_async_fn<F>(f: F) -> Self
    where
        F: AsyncFn(&JsValue, &[JsValue], &RefCell<&mut Context>) -> JsResult<JsValue> + 'static,
        F: Copy,
    {
        Self::from_copy_closure(move |this, args, context| {
            let (promise, resolvers) = JsPromise::new_pending(context);
            let this = this.clone();
            let args = args.to_vec();

            context.enqueue_job(
                NativeAsyncJob::new(async move |context| {
                    let result = f(&this, &args, context).await;

                    let context = &mut context.borrow_mut();
                    match result {
                        Ok(v) => resolvers.resolve.call(&JsValue::undefined(), &[v], context),
                        Err(e) => {
                            let e = e.into_opaque(context)?;
                            resolvers.reject.call(&JsValue::undefined(), &[e], context)
                        }
                    }
                })
                .into(),
            );

            Ok(promise.into())
        })
    }

    /// Creates a `NativeFunction` from a `Copy` closure.
    pub fn from_copy_closure<F>(closure: F) -> Self
    where
        F: Fn(&JsValue, &[JsValue], &mut Context) -> JsResult<JsValue> + Copy + 'static,
    {
        // SAFETY: The `Copy` bound ensures there are no traceable types inside the closure.
        unsafe { Self::from_closure(closure) }
    }

    /// Creates a `NativeFunction` from a `Copy` closure and a list of traceable captures.
    pub fn from_copy_closure_with_captures<F, T>(closure: F, captures: T) -> Self
    where
        F: Fn(&JsValue, &[JsValue], &T, &mut Context) -> JsResult<JsValue> + Copy + 'static,
        T: Trace + 'static,
    {
        // SAFETY: The `Copy` bound ensures there are no traceable types inside the closure.
        unsafe { Self::from_closure_with_captures(closure, captures) }
    }

    /// Creates a new `NativeFunction` from a closure.
    ///
    /// # Safety
    ///
    /// Passing a closure that contains a captured variable that needs to be traced by the garbage
    /// collector could cause an use after free, memory corruption or other kinds of **Undefined
    /// Behaviour**. See <https://github.com/Manishearth/rust-gc/issues/50> for a technical explanation
    /// on why that is the case.
    pub unsafe fn from_closure<F>(closure: F) -> Self
    where
        F: Fn(&JsValue, &[JsValue], &mut Context) -> JsResult<JsValue> + 'static,
    {
        // SAFETY: The caller must ensure the invariants of the closure hold.
        unsafe {
            Self::from_closure_with_captures(
                move |this, args, (), context| closure(this, args, context),
                (),
            )
        }
    }

    /// Create a new `NativeFunction` from a closure and a list of traceable captures.
    ///
    /// # Safety
    ///
    /// Passing a closure that contains a captured variable that needs to be traced by the garbage
    /// collector could cause an use after free, memory corruption or other kinds of **Undefined
    /// Behaviour**. See <https://github.com/Manishearth/rust-gc/issues/50> for a technical explanation
    /// on why that is the case.
    pub unsafe fn from_closure_with_captures<F, T>(closure: F, captures: T) -> Self
    where
        F: Fn(&JsValue, &[JsValue], &T, &mut Context) -> JsResult<JsValue> + 'static,
        T: Trace + 'static,
    {
        let boxed: Box<dyn TraceableClosure> = Box::new(Closure {
            f: closure,
            captures,
        });
        Self {
            inner: Inner::Closure(DeferredBox::pending(boxed)),
        }
    }

    /// Materializes a pending closure into `heap` as a fixed-size [`HeapBox`].
    #[inline]
    pub(crate) fn materialize_in(&mut self, heap: &mut boa_heap::Heap) {
        if let Inner::Closure(closure) = &mut self.inner {
            closure.materialize_in(heap);
        }
    }

    /// Calls this `NativeFunction`, forwarding the arguments to the corresponding function.
    #[inline]
    pub fn call(
        &self,
        this: &JsValue,
        args: &[JsValue],
        context: &mut Context,
    ) -> JsResult<JsValue> {
        match self.inner {
            Inner::PointerFn(FnPtr(f)) => f(this, args, context),
            Inner::Closure(ref c) => c.as_inner().call(this, args, context),
        }
    }

    /// The function pointer backing this `NativeFunction`, or `None` for a closure.
    ///
    /// Two builtins built from the same function item compare equal, which is how an optimized
    /// path tells an untouched intrinsic apart from one a script replaced.
    #[must_use]
    #[doc(hidden)]
    #[allow(missing_docs)]
    pub const fn as_fn_ptr(&self) -> Option<NativeFunctionPointer> {
        match &self.inner {
            Inner::PointerFn(FnPtr(f)) => Some(*f),
            Inner::Closure(_) => None,
        }
    }

    /// Converts this `NativeFunction` into a `JsFunction` without setting its name or length.
    ///
    /// Useful to create functions that will only be used once, such as callbacks.
    #[must_use]
    pub fn to_js_function(self, realm: &Realm) -> JsFunction {
        FunctionObjectBuilder::new(realm, self).build()
    }

    /// Converts this `NativeFunction` into a `JsFunction` in `heap` without setting its name or length.
    #[must_use]
    pub fn to_js_function_in(self, realm: &Realm, heap: &mut boa_heap::Heap) -> JsFunction {
        FunctionObjectBuilder::new(realm, self).build_in(heap)
    }
}

const NATIVE_FUNCTION_CALL_FN: fn(
    &JsObject,
    usize,
    &mut InternalMethodCallContext<'_>,
) -> JsResult<CallValue> = native_function_call;

/// Whether `vtable` dispatches `[[Call]]` directly to [`native_function_call`].
#[inline]
pub(crate) fn is_native_function_call(vtable: &'static InternalObjectMethods) -> bool {
    std::ptr::fn_addr_eq(vtable.__call__, NATIVE_FUNCTION_CALL_FN)
}

/// Invokes a [`NativeFunctionObject`] directly with borrowed `this` and `args` slices, avoiding
/// round-tripping arguments through `context.vm.stack` and skipping `swap_realm` when the target
/// realm already matches the active realm.
pub(crate) fn call_native_direct(
    obj: &JsObject,
    this: &JsValue,
    args: &[JsValue],
    native_source_info: crate::vm::NativeSourceInfo,
    context: &mut Context,
) -> JsResult<JsValue> {
    // We technically don't need this since native functions don't push any new frames to the
    // vm, but we'll eventually have to combine the native stack with the vm stack.
    context.check_runtime_limits()?;

    let (function, name, is_constructor, call_behavior, mut realm_to_swap) = {
        let native = obj
            .downcast_ref::<NativeFunctionObject>()
            .expect("the object should be a native function object");
        let swap = native
            .realm
            .as_ref()
            .filter(|r| *r != context.realm())
            .cloned();
        (
            native.f.clone(),
            native.name.clone(),
            native.constructor.is_some(),
            native.call_behavior,
            swap,
        )
    };

    let pc = context.vm.frame().pc;
    context
        .vm
        .shadow_stack
        .push_native(pc, name.clone(), native_source_info);

    // The realm that calls, for a function of another realm to ask; none for one of its own.
    let prev_caller = match realm_to_swap {
        Some(_) => context.vm.caller_realm.replace(context.realm().clone()),
        None => context.vm.caller_realm.take(),
    };
    if let Some(ref mut swap) = realm_to_swap {
        context.swap_realm(swap);
    }
    let prev_active = context.vm.native_active_function.replace(obj.clone());
    let prev_constructing = std::mem::replace(&mut context.vm.native_constructing, false);

    let result = if is_constructor {
        match call_behavior {
            NativeCallBehavior::Default => function.call(&JsValue::undefined(), args, context),
            NativeCallBehavior::ForwardThis => function.call(this, args, context),
            NativeCallBehavior::RejectClass => Err(JsNativeError::typ()
                .with_message(format!(
                    "Class constructor {} cannot be invoked without 'new'",
                    name.to_std_string_escaped()
                ))
                .into()),
            NativeCallBehavior::RejectNative => Err(JsNativeError::error()
                .with_message("Requires constructor call")
                .into()),
        }
    } else {
        function.call(this, args, context)
    }
    .map_err(|err| err.inject_realm(context.realm().clone()));
    context.sample_native_return();

    context.vm.native_constructing = prev_constructing;
    context.vm.native_active_function = prev_active;
    if let Some(ref mut swap) = realm_to_swap {
        context.swap_realm(swap);
    }
    context.vm.caller_realm = prev_caller;

    context.vm.shadow_stack.pop();

    result
}

/// Call this object.
///
/// # Panics
///
/// Panics if the object is currently mutably borrowed.
// <https://tc39.es/ecma262/#sec-built-in-function-objects-call-thisargument-argumentslist>
pub(crate) fn native_function_call(
    obj: &JsObject,
    argument_count: usize,
    context: &mut InternalMethodCallContext<'_>,
) -> JsResult<CallValue> {
    let args = context
        .vm
        .stack
        .calling_convention_pop_arguments(argument_count);
    let _func = context.vm.stack.pop();
    let this = context.vm.stack.pop();
    let native_source_info = context.native_source_info();

    let result = call_native_direct(obj, &this, &args, native_source_info, context)?;
    context.vm.stack.push(result);

    Ok(CallValue::Complete)
}

/// Construct an instance of this object with the specified arguments.
///
/// # Panics
///
/// Panics if the object is currently mutably borrowed.
// <https://tc39.es/ecma262/#sec-built-in-function-objects-construct-argumentslist-newtarget>
fn native_function_construct(
    obj: &JsObject,
    argument_count: usize,
    context: &mut InternalMethodCallContext<'_>,
) -> JsResult<CallValue> {
    // We technically don't need this since native functions don't push any new frames to the
    // vm, but we'll eventually have to combine the native stack with the vm stack.
    context.check_runtime_limits()?;
    let this_function_object = obj.clone();

    let NativeFunctionObject {
        f: function,
        name,
        constructor,
        call_behavior: _,
        realm,
    } = obj
        .downcast_ref::<NativeFunctionObject>()
        .expect("the object should be a native function object")
        .clone();

    let pc = context.vm.frame().pc;
    let native_source_info = context.native_source_info();
    context
        .vm
        .shadow_stack
        .push_native(pc, name, native_source_info);

    let mut realm = realm.unwrap_or_else(|| context.realm().clone());

    let calling = context.realm().clone();
    let prev_caller = if realm == calling {
        context.vm.caller_realm.take()
    } else {
        context.vm.caller_realm.replace(calling)
    };
    context.swap_realm(&mut realm);
    let prev_active = context
        .vm
        .native_active_function
        .replace(this_function_object);
    let prev_constructing = std::mem::replace(&mut context.vm.native_constructing, true);

    let new_target = context.vm.stack.pop();
    let args = context
        .vm
        .stack
        .calling_convention_pop_arguments(argument_count);
    let _func = context.vm.stack.pop();
    let _this = context.vm.stack.pop();

    let result = function
        .call(&new_target, &args, context)
        .map_err(|err| err.inject_realm(context.realm().clone()))
        .and_then(|v| match v.variant() {
            JsVariant::Object(o) => Ok(o.clone()),
            val => {
                if constructor.expect("must be a constructor").is_base() || val.is_undefined() {
                    let prototype = get_prototype_from_constructor(
                        &new_target,
                        StandardConstructors::object,
                        context,
                    )?;
                    let ctx: &mut Context = context;
                    Ok(JsObject::from_proto_and_data_with_shared_shape_in(
                        &ctx.root_shape,
                        prototype,
                        OrdinaryObject,
                        &mut ctx.heap,
                    )
                    .upcast())
                } else {
                    Err(JsNativeError::typ()
                        .with_message("derived constructor can only return an Object or undefined")
                        .into())
                }
            }
        });
    context.sample_native_return();

    context.vm.native_constructing = prev_constructing;
    context.vm.native_active_function = prev_active;
    context.swap_realm(&mut realm);
    context.vm.caller_realm = prev_caller;

    context.vm.shadow_stack.pop();

    context.vm.stack.push(result?);

    Ok(CallValue::Complete)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Source, js_string, property::Attribute};

    #[test]
    fn native_call_behavior_forward_and_reject() {
        let mut ctx = Context::default();
        let realm = ctx.realm().clone();

        let forward = FunctionObjectBuilder::new(
            &realm,
            NativeFunction::from_fn_ptr(|this, _, cx| {
                if cx.is_native_construct() {
                    let obj = JsObject::with_object_proto_in(
                        cx.intrinsics().constructors().object().prototype(),
                        cx.heap_mut(),
                    );
                    obj.set(js_string!("kind"), js_string!("new"), false, cx)?;
                    return Ok(obj.into());
                }
                if let Some(target) = this.as_object() {
                    target.set(js_string!("kind"), js_string!("call"), false, cx)?;
                    return Ok(target.into());
                }
                Ok(js_string!("bare").into())
            }),
        )
        .name(js_string!("Forward"))
        .constructor(true)
        .call_behavior(NativeCallBehavior::ForwardThis)
        .build_in(ctx.heap_mut());

        let reject_class = FunctionObjectBuilder::new(
            &realm,
            NativeFunction::from_fn_ptr(|_, _, cx| {
                assert!(cx.is_native_construct());
                Ok(JsObject::with_object_proto_in(
                    cx.intrinsics().constructors().object().prototype(),
                    cx.heap_mut(),
                )
                .into())
            }),
        )
        .name(js_string!("OnlyClass"))
        .constructor(true)
        .call_behavior(NativeCallBehavior::RejectClass)
        .build_in(ctx.heap_mut());

        let reject_native = FunctionObjectBuilder::new(
            &realm,
            NativeFunction::from_fn_ptr(|_, _, cx| {
                assert!(cx.is_native_construct());
                Ok(JsObject::with_object_proto_in(
                    cx.intrinsics().constructors().object().prototype(),
                    cx.heap_mut(),
                )
                .into())
            }),
        )
        .name(js_string!("OnlyNative"))
        .constructor(true)
        .call_behavior(NativeCallBehavior::RejectNative)
        .build_in(ctx.heap_mut());

        for (name, func) in [
            ("Forward", forward),
            ("OnlyClass", reject_class),
            ("OnlyNative", reject_native),
        ] {
            ctx.register_global_property(
                JsString::from(name),
                func,
                Attribute::WRITABLE | Attribute::CONFIGURABLE,
            )
            .unwrap();
        }

        let res = ctx
            .eval(Source::from_bytes(
                r"
                const a = new Forward();
                const holder = {};
                Forward.call(holder);
                const bare = Forward();
                let classErr = '';
                try { OnlyClass(); } catch (e) { classErr = e.name + ':' + e.message; }
                let nativeErr = '';
                try { OnlyNative.call({}); } catch (e) { nativeErr = e.name + ':' + e.message; }
                const c = new OnlyClass();
                const n = new OnlyNative();
                [a.kind, holder.kind, bare, classErr, nativeErr, typeof c, typeof n].join('|')
                ",
            ))
            .unwrap();
        assert_eq!(
            res.to_string(&mut ctx).unwrap().to_std_string_escaped(),
            "new|call|bare|TypeError:Class constructor OnlyClass cannot be invoked without 'new'|Error:Requires constructor call|object|object"
        );
    }
}
