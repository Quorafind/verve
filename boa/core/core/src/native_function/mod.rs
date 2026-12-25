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

/// Zero-`GlobalSlot` native constructor function pointer invoked directly by JIT `ConstructGeneric`
/// when `new_target == ctor` in the active realm, returning the allocated object's [`boa_heap::CellPtr`].
pub type FastCellCtorFn =
    fn(boa_heap::CellPtr, &[JsValue], &mut Context) -> JsResult<boa_heap::CellPtr>;

#[derive(Clone, Debug)]
/// The data of an object containing a `NativeFunction`.
pub struct NativeFunctionObject {
    /// The rust function.
    #[doc(hidden)]
    #[allow(missing_docs)]
    pub f: NativeFunction,

    /// Optional zero-handle fast constructor returning a raw [`boa_heap::CellPtr`].
    pub(crate) fast_cell_ctor: Option<FastCellCtorFn>,

    /// JavaScript name of the function.
    pub(crate) name: JsString,

    /// The kind of the function constructor if it is a constructor.
    pub(crate) constructor: Option<ConstructorKind>,

    /// How ordinary `[[Call]]` behaves when `constructor.is_some()`.
    pub(crate) call_behavior: NativeCallBehavior,

    /// The [`Realm`] in which the function is defined, or `None` if the realm is uninitialized.
    pub(crate) realm: Option<Realm>,
}

impl NativeFunctionObject {
    /// Attaches a zero-handle fast constructor pointer for same-realm `new Ctor(...)` calls.
    #[doc(hidden)]
    #[inline]
    pub fn set_fast_cell_ctor(&mut self, fast_ctor: FastCellCtorFn) {
        self.fast_cell_ctor = Some(fast_ctor);
    }

    /// Returns `(fast_cell_ctor, name)` when this same-realm constructor provides a zero-handle
    /// cell-returning fast path.
    #[doc(hidden)]
    #[inline]
    #[must_use]
    pub fn same_realm_fast_cell_ctor(
        &self,
        active_realm: &Realm,
    ) -> Option<(FastCellCtorFn, JsString)> {
        self.constructor?;
        let fp = self.fast_cell_ctor?;
        if self.realm.as_ref().is_none_or(|r| r == active_realm) {
            Some((fp, self.name.clone()))
        } else {
            None
        }
    }
    /// Returns `(fn_ptr, name)` when this native callable is a non-constructor pure function
    /// pointer belonging to `active_realm` (or realm-less).
    #[doc(hidden)]
    #[inline]
    #[must_use]
    pub fn same_realm_fn_ptr(
        &self,
        active_realm: &Realm,
    ) -> Option<(NativeFunctionPointer, JsString)> {
        if self.constructor.is_some() {
            return None;
        }
        let fp = self.f.as_fn_ptr()?;
        if self.realm.as_ref().is_none_or(|r| r == active_realm) {
            Some((fp, self.name.clone()))
        } else {
            None
        }
    }

    /// Returns `(fn_ptr, name, constructor_kind)` when this is a same-realm constructor backed by
    /// a plain [`NativeFunctionPointer`], enabling JIT `ConstructGeneric` to bypass `JsObject::construct`
    /// and a redundant downcast.
    #[doc(hidden)]
    #[inline]
    #[must_use]
    pub fn same_realm_ctor_fn_ptr(
        &self,
        active_realm: &Realm,
    ) -> Option<(NativeFunctionPointer, JsString, ConstructorKind)> {
        let ctor_kind = self.constructor?;
        let fp = self.f.as_fn_ptr()?;
        if self.realm.as_ref().is_none_or(|r| r == active_realm) {
            Some((fp, self.name.clone(), ctor_kind))
        } else {
            None
        }
    }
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

const NATIVE_FUNCTION_CONSTRUCT_FN: fn(
    &JsObject,
    usize,
    &mut InternalMethodCallContext<'_>,
) -> JsResult<CallValue> = native_function_construct;

/// Whether `vtable` dispatches `[[Call]]` directly to [`native_function_call`].
#[inline]
pub(crate) fn is_native_function_call(vtable: &'static InternalObjectMethods) -> bool {
    std::ptr::fn_addr_eq(vtable.__call__, NATIVE_FUNCTION_CALL_FN)
}

/// Whether `vtable` dispatches `[[Construct]]` directly to [`native_function_construct`].
#[inline]
pub(crate) fn is_native_function_construct(vtable: &'static InternalObjectMethods) -> bool {
    std::ptr::fn_addr_eq(vtable.__construct__, NATIVE_FUNCTION_CONSTRUCT_FN)
}

/// Invokes a [`NativeFunctionObject`] directly with borrowed `this` and `args` slices, avoiding
/// round-tripping arguments through `context.vm.stack`, skipping `NativeFunction::clone` for pure
/// function pointers, and skipping `swap_realm` when the target realm already matches the active realm.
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

    let (
        fn_ptr,
        closure_fn,
        name_for_shadow,
        name_for_reject,
        is_constructor,
        call_behavior,
        mut realm_to_swap,
    ) = {
        let native = obj
            .downcast_ref::<NativeFunctionObject>()
            .expect("the object should be a native function object");
        let swap = native
            .realm
            .as_ref()
            .filter(|r| *r != context.realm())
            .cloned();
        let fn_ptr = native.f.as_fn_ptr();
        let closure_fn = if fn_ptr.is_some() {
            None
        } else {
            Some(native.f.clone())
        };
        let is_ctor = native.constructor.is_some();
        let name_for_reject = (is_ctor
            && matches!(native.call_behavior, NativeCallBehavior::RejectClass))
        .then(|| native.name.clone());
        (
            fn_ptr,
            closure_fn,
            native.name.clone(),
            name_for_reject,
            is_ctor,
            native.call_behavior,
            swap,
        )
    };

    let pc = context.vm.frame().pc;
    context
        .vm
        .shadow_stack
        .push_native(pc, name_for_shadow, native_source_info);

    // The realm that calls, for a function of another realm to ask; none for one of its own.
    let had_caller_realm = realm_to_swap.is_some() || context.vm.caller_realm.is_some();
    let prev_caller = if realm_to_swap.is_some() {
        context.vm.caller_realm.replace(context.realm().clone())
    } else if had_caller_realm {
        context.vm.caller_realm.take()
    } else {
        None
    };
    if let Some(ref mut swap) = realm_to_swap {
        context.swap_realm(swap);
    }
    let prev_active = context.vm.native_active_function.replace(obj.clone());
    let prev_constructing = std::mem::replace(&mut context.vm.native_constructing, false);

    let invoke = |recv: &JsValue, ctx: &mut Context| -> JsResult<JsValue> {
        if let Some(fp) = fn_ptr {
            fp(recv, args, ctx)
        } else if let Some(ref func) = closure_fn {
            func.call(recv, args, ctx)
        } else {
            unreachable!("either fn_ptr or closure_fn is set")
        }
    };

    let result = if is_constructor {
        match call_behavior {
            NativeCallBehavior::Default => invoke(&JsValue::undefined(), context),
            NativeCallBehavior::ForwardThis => invoke(this, context),
            NativeCallBehavior::RejectClass => Err(JsNativeError::typ()
                .with_message(format!(
                    "Class constructor {} cannot be invoked without 'new'",
                    name_for_reject
                        .as_ref()
                        .map_or_else(String::new, JsString::to_std_string_escaped)
                ))
                .into()),
            NativeCallBehavior::RejectNative => Err(JsNativeError::error()
                .with_message("Requires constructor call")
                .into()),
        }
    } else {
        invoke(this, context)
    }
    .map_err(|err| err.inject_realm(context.realm().clone()));
    context.sample_native_return();

    context.vm.native_constructing = prev_constructing;
    context.vm.native_active_function = prev_active;
    if let Some(ref mut swap) = realm_to_swap {
        context.swap_realm(swap);
    }
    if had_caller_realm {
        context.vm.caller_realm = prev_caller;
    }

    context.vm.shadow_stack.pop();

    result
}

/// Fast path for invoking a same-realm, non-constructor pure [`NativeFunctionPointer`] directly
/// from JIT runtime helpers, moving `obj` into `native_active_function` without a redundant
/// `GlobalSlot` clone or second downcast.
#[doc(hidden)]
#[inline]
pub fn call_native_fn_ptr_direct(
    obj: JsObject,
    fp: NativeFunctionPointer,
    name: JsString,
    this: &JsValue,
    args: &[JsValue],
    native_source_info: crate::vm::NativeSourceInfo,
    context: &mut Context,
) -> JsResult<JsValue> {
    context.check_runtime_limits()?;

    let pc = context.vm.frame().pc;
    context
        .vm
        .shadow_stack
        .push_native(pc, name, native_source_info);

    let prev_caller = if context.vm.caller_realm.is_some() {
        context.vm.caller_realm.take()
    } else {
        None
    };
    let prev_active = context.vm.native_active_function.replace(obj);
    let prev_constructing = std::mem::replace(&mut context.vm.native_constructing, false);

    let result = fp(this, args, context).map_err(|err| err.inject_realm(context.realm().clone()));
    context.sample_native_return();

    context.vm.native_constructing = prev_constructing;
    context.vm.native_active_function = prev_active;
    if prev_caller.is_some() {
        context.vm.caller_realm = prev_caller;
    }

    context.vm.shadow_stack.pop();

    result
}

/// Zero-`GlobalSlot` fast path for constructing a same-realm native constructor directly from JIT
/// `rt_t2_construct_generic`, avoiding allocating temporary `GlobalSlot` handles for `ctor`,
/// `new_target`, or the returned object.
#[doc(hidden)]
#[inline]
pub fn construct_native_fast_cell_direct(
    ctor_cell: boa_heap::CellPtr,
    fp: FastCellCtorFn,
    name: JsString,
    args: &[JsValue],
    native_source_info: crate::vm::NativeSourceInfo,
    context: &mut Context,
) -> JsResult<boa_heap::CellPtr> {
    context.check_runtime_limits()?;

    let pc = context.vm.frame().pc;
    context
        .vm
        .shadow_stack
        .push_native(pc, name, native_source_info);

    let prev_caller = if context.vm.caller_realm.is_some() {
        context.vm.caller_realm.take()
    } else {
        None
    };
    let prev_constructing = std::mem::replace(&mut context.vm.native_constructing, true);

    let result =
        fp(ctor_cell, args, context).map_err(|err| err.inject_realm(context.realm().clone()));
    context.sample_native_return();

    context.vm.native_constructing = prev_constructing;
    if prev_caller.is_some() {
        context.vm.caller_realm = prev_caller;
    }

    context.vm.shadow_stack.pop();

    result
}

/// Fast path for constructing a same-realm plain [`NativeFunctionPointer`] constructor directly
/// from JIT `rt_t2_construct_generic`, returning the raw [`boa_heap::CellPtr`] directly without
/// cloning the returned [`JsObject`] handle.
#[doc(hidden)]
#[inline]
pub fn construct_native_cell_ptr_direct(
    obj: JsObject,
    fp: NativeFunctionPointer,
    name: JsString,
    constructor: ConstructorKind,
    args: &[JsValue],
    native_source_info: crate::vm::NativeSourceInfo,
    context: &mut Context,
) -> JsResult<boa_heap::CellPtr> {
    context.check_runtime_limits()?;

    let pc = context.vm.frame().pc;
    context
        .vm
        .shadow_stack
        .push_native(pc, name, native_source_info);

    let prev_caller = if context.vm.caller_realm.is_some() {
        context.vm.caller_realm.take()
    } else {
        None
    };
    let new_target_val = JsValue::from(obj.clone());
    let prev_active = context.vm.native_active_function.replace(obj);
    let prev_constructing = std::mem::replace(&mut context.vm.native_constructing, true);

    let result = fp(&new_target_val, args, context)
        .map_err(|err| err.inject_realm(context.realm().clone()))
        .and_then(|v| {
            if let Some(cell) = v.with_object(JsObject::cell_ptr) {
                return Ok(cell);
            }
            if constructor.is_base() || v.is_undefined() {
                let prototype = get_prototype_from_constructor(
                    &new_target_val,
                    StandardConstructors::object,
                    context,
                )?;
                Ok(JsObject::from_proto_and_data_with_shared_shape_in(
                    &context.root_shape,
                    prototype,
                    OrdinaryObject,
                    &mut context.heap,
                )
                .cell_ptr())
            } else {
                Err(JsNativeError::typ()
                    .with_message("derived constructor can only return an Object or undefined")
                    .into())
            }
        });
    context.sample_native_return();

    context.vm.native_constructing = prev_constructing;
    context.vm.native_active_function = prev_active;
    if prev_caller.is_some() {
        context.vm.caller_realm = prev_caller;
    }

    context.vm.shadow_stack.pop();

    result
}

/// Fast path for constructing a same-realm plain [`NativeFunctionPointer`] constructor directly
/// from JIT `rt_t2_construct_generic`, avoiding `JsObject::construct`, a second downcast, and
/// `realm` swap overhead when `new_target == ctor`.
#[doc(hidden)]
#[inline]
pub fn construct_native_fn_ptr_direct(
    obj: JsObject,
    fp: NativeFunctionPointer,
    name: JsString,
    constructor: ConstructorKind,
    args: &[JsValue],
    native_source_info: crate::vm::NativeSourceInfo,
    context: &mut Context,
) -> JsResult<JsObject> {
    context.check_runtime_limits()?;

    let pc = context.vm.frame().pc;
    context
        .vm
        .shadow_stack
        .push_native(pc, name, native_source_info);

    let prev_caller = if context.vm.caller_realm.is_some() {
        context.vm.caller_realm.take()
    } else {
        None
    };
    let new_target_val = JsValue::from(obj.clone());
    let prev_active = context.vm.native_active_function.replace(obj);
    let prev_constructing = std::mem::replace(&mut context.vm.native_constructing, true);

    let result = fp(&new_target_val, args, context)
        .map_err(|err| err.inject_realm(context.realm().clone()))
        .and_then(|v| match v.variant() {
            JsVariant::Object(o) => Ok(o.clone()),
            val => {
                if constructor.is_base() || val.is_undefined() {
                    let prototype = get_prototype_from_constructor(
                        &new_target_val,
                        StandardConstructors::object,
                        context,
                    )?;
                    Ok(JsObject::from_proto_and_data_with_shared_shape_in(
                        &context.root_shape,
                        prototype,
                        OrdinaryObject,
                        &mut context.heap,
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
    if prev_caller.is_some() {
        context.vm.caller_realm = prev_caller;
    }

    context.vm.shadow_stack.pop();

    result
}

/// Constructs via a [`NativeFunctionObject`] directly with borrowed `args` and `new_target`,
/// avoiding round-tripping through `context.vm.stack` and skipping `swap_realm` when same-realm.
pub(crate) fn construct_native_direct(
    obj: &JsObject,
    args: &[JsValue],
    new_target: &JsObject,
    native_source_info: crate::vm::NativeSourceInfo,
    context: &mut Context,
) -> JsResult<JsObject> {
    context.check_runtime_limits()?;

    let (fn_ptr, closure_fn, name, constructor, mut realm_to_swap) = {
        let native = obj
            .downcast_ref::<NativeFunctionObject>()
            .expect("the object should be a native function object");
        let swap = native
            .realm
            .as_ref()
            .filter(|r| *r != context.realm())
            .cloned();
        let fn_ptr = native.f.as_fn_ptr();
        let closure_fn = if fn_ptr.is_some() {
            None
        } else {
            Some(native.f.clone())
        };
        (
            fn_ptr,
            closure_fn,
            native.name.clone(),
            native.constructor,
            swap,
        )
    };

    let pc = context.vm.frame().pc;
    context
        .vm
        .shadow_stack
        .push_native(pc, name, native_source_info);

    let prev_caller = match realm_to_swap {
        Some(_) => context.vm.caller_realm.replace(context.realm().clone()),
        None => context.vm.caller_realm.take(),
    };
    if let Some(ref mut swap) = realm_to_swap {
        context.swap_realm(swap);
    }
    let prev_active = context.vm.native_active_function.replace(obj.clone());
    let prev_constructing = std::mem::replace(&mut context.vm.native_constructing, true);

    let new_target_val = JsValue::from(new_target.clone());
    let call_out = if let Some(fp) = fn_ptr {
        fp(&new_target_val, args, context)
    } else if let Some(ref func) = closure_fn {
        func.call(&new_target_val, args, context)
    } else {
        unreachable!("either fn_ptr or closure_fn is set")
    };

    let result = call_out
        .map_err(|err| err.inject_realm(context.realm().clone()))
        .and_then(|v| match v.variant() {
            JsVariant::Object(o) => Ok(o.clone()),
            val => {
                if constructor.expect("must be a constructor").is_base() || val.is_undefined() {
                    let prototype = get_prototype_from_constructor(
                        &new_target_val,
                        StandardConstructors::object,
                        context,
                    )?;
                    Ok(JsObject::from_proto_and_data_with_shared_shape_in(
                        &context.root_shape,
                        prototype,
                        OrdinaryObject,
                        &mut context.heap,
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
    let new_target = context.vm.stack.pop();
    let args = context
        .vm
        .stack
        .calling_convention_pop_arguments(argument_count);
    let _func = context.vm.stack.pop();
    let _this = context.vm.stack.pop();
    let native_source_info = context.native_source_info();

    let new_target_obj = new_target.as_object().expect("newTarget must be an object");
    let result = construct_native_direct(obj, &args, &new_target_obj, native_source_info, context)?;
    context.vm.stack.push(result);

    Ok(CallValue::Complete)
}
