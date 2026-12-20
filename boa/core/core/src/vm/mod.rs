//! Boa's ECMAScript Virtual Machine
//!
//! The Virtual Machine (VM) handles generating instructions, then executing them.
//! This module will provide an instruction set for the AST to use, various traits,
//! plus an interpreter to execute those instructions

use crate::{
    Context, JsError, JsExpect, JsNativeError, JsObject, JsResult, JsString, JsValue, Module,
    builtins::promise::{PromiseCapability, ResolvingFunctions},
    environments::EnvironmentStack,
    object::JsFunction,
    object::shape::{WeakShape, slot::Slot},
    realm::Realm,
    script::{HeapScript, Script},
};
use boa_heap::Trace;
#[allow(unused_imports)]
#[doc(hidden)]
pub use opcode::{Instruction, InstructionIterator, Opcode};
use shadow_stack::ShadowStack;
use std::{cell::Cell, path::Path};

pub use options::{DeoptStress, GcZeal, HeapOptions, HeapOptionsGuard, TierMode};
pub use runtime_limits::RuntimeLimits;
pub use sampling::{JsProfile, ProfileSnapshot, SampleHandle};
pub use {
    call_frame::{CallFrame, GeneratorResumeKind},
    code_block::CodeBlock,
    source_info::{NativeSourceInfo, SourcePath},
};
#[doc(hidden)]
pub use {
    call_frame::{CallFrameFlags, Lent},
    code_block::{
        ArrayLiteralElement, ArrayLiteralSite, CodeBlockFlags, Constant, GlobalFunctionBinding,
        Handler, LazyCode, ObjectLiteralSite, create_function_object, create_function_object_fast,
    },
    completion_record::CompletionRecord,
    frame::JsStack,
    sfi::SharedFunctionInfo,
};

#[doc(hidden)]
#[allow(
    missing_docs,
    missing_debug_implementations,
    missing_copy_implementations,
    unreachable_pub
)]
pub mod cache_ir;
#[allow(missing_docs)]
mod call_frame;
#[doc(hidden)]
#[allow(
    missing_docs,
    missing_debug_implementations,
    missing_copy_implementations,
    unreachable_pub
)]
pub mod code_block;
#[allow(missing_docs)]
mod completion_record;
#[doc(hidden)]
#[allow(
    missing_docs,
    missing_debug_implementations,
    missing_copy_implementations,
    unreachable_pub
)]
pub mod feedback;
#[doc(hidden)]
#[allow(
    missing_docs,
    missing_debug_implementations,
    missing_copy_implementations,
    unreachable_pub
)]
pub mod frame;
#[doc(hidden)]
#[allow(
    missing_docs,
    missing_debug_implementations,
    missing_copy_implementations,
    unreachable_pub
)]
pub mod interp;
pub(crate) mod options;
mod runtime_limits;
#[doc(hidden)]
#[allow(
    missing_docs,
    missing_debug_implementations,
    missing_copy_implementations,
    unreachable_pub
)]
pub mod sfi;

#[cfg(feature = "jit")]
pub mod jit;
#[doc(hidden)]
#[allow(
    missing_docs,
    missing_debug_implementations,
    missing_copy_implementations,
    unreachable_pub
)]
pub mod opcode;
#[allow(missing_docs)]
pub(crate) mod sampling;
#[doc(hidden)]
#[allow(
    missing_docs,
    missing_debug_implementations,
    missing_copy_implementations,
    unreachable_pub
)]
pub mod shadow_stack;
#[cfg(feature = "jit")]
pub use jit::{
    DEOPT_REASON_COUNT, DEOPT_REASON_NAMES, JitOptions, JitStats, JitUnavailable, jit_unavailable,
    object_layout_checked,
};
#[cfg(feature = "flowgraph")]
pub mod flowgraph;
#[doc(hidden)]
#[allow(
    missing_docs,
    missing_debug_implementations,
    missing_copy_implementations,
    unreachable_pub
)]
pub mod source_info;
#[cfg(test)]
pub(crate) use code_block::LiteralShapeCache;
#[cfg(test)]
mod tests;

/// Virtual Machine.
#[derive(Debug)]
pub struct Vm {
    /// The call frame stack.
    ///
    /// The current frame is always the last element. A dummy frame is always
    /// present at position 0 so the stack is never empty.
    #[doc(hidden)]
    pub frames: Vec<CallFrame>,

    #[doc(hidden)]
    #[allow(missing_docs)]
    pub stack: JsStack,

    #[doc(hidden)]
    #[allow(missing_docs)]
    pub return_value: crate::heap::TracedValue,

    /// When an error is thrown, the pending exception is set.
    ///
    /// If we throw an empty exception ([`None`]), this means that `return()` was called on a generator,
    /// propagating though the exception handlers and executing the finally code (if any).
    ///
    /// See [`ReThrow`](crate::vm::Opcode::ReThrow) and [`ReThrow`](crate::vm::Opcode::Exception) opcodes.
    ///
    /// This eliminates the conversion between [`crate::JsNativeError`] and [`crate::JsValue`] if not needed.
    #[doc(hidden)]
    pub pending_exception: Option<JsError>,
    #[doc(hidden)]
    #[allow(missing_docs)]
    pub runtime_limits: RuntimeLimits,

    /// What other threads ask of what is running: to stop
    /// ([`Context::interrupt_handle`](crate::Context::interrupt_handle)), or for a sample of the
    /// stack ([`Context::sample_handle`](crate::Context::sample_handle)). Made when a handle is
    /// first asked for.
    #[doc(hidden)]
    pub requests: Option<std::sync::Arc<sampling::Requests>>,

    /// Counts the samples asked for, once a profile is started
    /// ([`Context::start_js_profile`](crate::Context::start_js_profile)).
    pub(crate) sampler: Option<Box<sampling::Sampler>>,

    /// This is used to assign a native (rust) function as the active function,
    /// because we don't push a frame for them.
    #[doc(hidden)]
    pub native_active_function: Option<JsObject>,

    /// The realm that called the native function running, when it is not the function's own:
    /// see [`Context::caller_realm`](crate::Context::caller_realm).
    #[doc(hidden)]
    pub caller_realm: Option<Realm>,

    /// Whether the currently executing native function was invoked via `[[Construct]]` (`new`).
    #[doc(hidden)]
    pub native_constructing: bool,

    /// Number of nested host calls that re-enter the VM via `Context::run()`.
    ///
    /// This is incremented by high-level host entry points such as
    /// [`JsObject::call`](crate::object::JsObject::call) and
    /// [`JsObject::construct`](crate::object::JsObject::construct).
    #[doc(hidden)]
    pub host_call_depth: usize,

    /// Where `prototype` is in the last shared shape of a constructor that `function_construct`
    /// read it from: the shape (weakly held) and the slot of the data property.
    pub(crate) construct_prototype_slot: Option<(WeakShape, Slot)>,

    /// Fixed-size direct-mapped megamorphic data-property cache (cleared on every GC).
    #[doc(hidden)]
    pub megamorphic_cache: cache_ir::MegamorphicCache,

    /// How many runs of the interpreter are nested on the native stack.
    #[doc(hidden)]
    pub run_depth: usize,

    /// Where the native stack was when the outermost run started.
    #[doc(hidden)]
    pub native_stack_base: usize,

    #[doc(hidden)]
    #[allow(missing_docs)]
    pub shadow_stack: ShadowStack,

    /// Explicit [`boa_heap`] roots held on the VM stack during incremental J1 migration.
    pub(crate) heap_roots: Vec<boa_heap::CellPtr>,

    /// Remaining bytecode-byte budget before invoking [`Context::tiering_safepoint`].
    #[doc(hidden)]
    pub tiering_budget: Cell<i32>,

    /// Total number of tiering safepoints triggered on this VM (diagnostic / testing counter).
    #[doc(hidden)]
    pub safepoint_count: Cell<u64>,

    /// The JIT's runtime options.
    #[cfg(feature = "jit")]
    #[doc(hidden)]
    pub jit_options: JitOptions,

    /// Opaque per-`Vm` JIT state owned by the active `boa_jit` backend.
    #[cfg(feature = "jit")]
    #[doc(hidden)]
    pub jit_state: Box<dyn jit::JitState>,

    /// Set on frame push or tiering safepoint so the T0 loop checks T1 entry with zero per-op cost.
    #[cfg(feature = "jit")]
    #[doc(hidden)]
    pub jit_check_pending: Cell<bool>,

    /// Reusable `boa_regex` R2 JIT backtracking stack (avoids per-call TLS `RefCell` borrow).
    #[doc(hidden)]
    pub regex_bt_stack: Vec<u64>,

    #[cfg(feature = "trace")]
    #[doc(hidden)]
    #[allow(missing_docs)]
    pub trace: bool,
    #[cfg(feature = "trace")]
    #[doc(hidden)]
    #[allow(missing_docs)]
    pub current_frame: Option<*const CallFrame>,
}

/// Arguments popped off the [`Stack`]: inline when there are few, else in a `Vec`.
#[doc(hidden)]
#[allow(missing_docs)]
#[derive(Debug)]
pub enum PoppedArguments {
    Inline(arrayvec::ArrayVec<JsValue, { PoppedArguments::INLINE }>),
    Heap(Vec<JsValue>),
}

impl PoppedArguments {
    /// How many arguments are kept inline.
    const INLINE: usize = 6;
}

impl IntoIterator for PoppedArguments {
    type Item = JsValue;
    type IntoIter = std::iter::Chain<
        arrayvec::IntoIter<JsValue, { PoppedArguments::INLINE }>,
        std::vec::IntoIter<JsValue>,
    >;

    fn into_iter(self) -> Self::IntoIter {
        match self {
            Self::Inline(arguments) => arguments.into_iter().chain(Vec::new()),
            Self::Heap(arguments) => arrayvec::ArrayVec::new().into_iter().chain(arguments),
        }
    }
}

impl std::ops::Deref for PoppedArguments {
    type Target = [JsValue];

    fn deref(&self) -> &[JsValue] {
        match self {
            Self::Inline(arguments) => arguments,
            Self::Heap(arguments) => arguments,
        }
    }
}

/// Active runnable in the current vm context.
#[derive(Debug, Clone, Trace)]
pub enum ActiveRunnable {
    /// A [**Script Record**](https://tc39.es/ecma262/#sec-script-records)
    Script(Script),
    /// A [**Source Text Module Record**](https://tc39.es/ecma262/#sec-source-text-module-records).
    Module(Module),
}

impl ActiveRunnable {
    /// Converts this rooted runnable into an unrooted in-heap [`HeapActiveRunnable`].
    #[inline]
    #[must_use]
    pub(crate) fn to_heap(&self) -> HeapActiveRunnable {
        match self {
            Self::Script(script) => HeapActiveRunnable::Script(script.to_heap()),
            Self::Module(module) => HeapActiveRunnable::Module(module.to_heap()),
        }
    }

    /// Gets the path of the runnable, if it has one.
    #[must_use]
    pub fn path(&self) -> Option<&Path> {
        match self {
            Self::Script(script) => script.path(),
            Self::Module(module) => module.path(),
        }
    }
}

/// Unrooted in-heap representation of [`ActiveRunnable`].
#[doc(hidden)]
#[allow(missing_docs)]
#[derive(Debug, Clone, Trace)]
pub enum HeapActiveRunnable {
    Script(HeapScript),
    Module(crate::module::HeapModule),
}

impl HeapActiveRunnable {
    /// Upgrades this in-heap runnable into a rooted [`ActiveRunnable`].
    #[inline]
    #[must_use]
    pub(crate) fn to_active_runnable(&self) -> ActiveRunnable {
        match self {
            Self::Script(script) => ActiveRunnable::Script(script.to_script()),
            Self::Module(module) => ActiveRunnable::Module(module.to_module()),
        }
    }
}

impl Vm {
    /// Creates a new virtual machine in `heap`.
    pub(crate) fn new_in(realm: Realm, heap: &mut boa_heap::Heap) -> Self {
        let mut frames = Vec::with_capacity(16);
        frames.push(CallFrame::new(
            crate::heap::HeapBox::new_in(CodeBlock::new(JsString::default(), 0, true), heap),
            None,
            EnvironmentStack::new(),
            realm,
        ));
        #[cfg(feature = "jit")]
        let jit_options = JitOptions::from_env();
        #[cfg(feature = "jit")]
        let jit_state = (jit::hooks().create_state)(&jit_options);
        Self {
            frames,
            stack: JsStack::new(),
            return_value: crate::heap::TracedValue::undefined(),
            pending_exception: None,
            runtime_limits: RuntimeLimits::default(),
            requests: None,
            sampler: None,
            native_active_function: None,
            caller_realm: None,
            native_constructing: false,
            host_call_depth: 0,
            construct_prototype_slot: None,
            megamorphic_cache: cache_ir::MegamorphicCache::new(),
            run_depth: 0,
            native_stack_base: 0,
            shadow_stack: ShadowStack::default(),
            heap_roots: Vec::new(),
            tiering_budget: Cell::new(interp::INITIAL_TIERING_BUDGET),
            safepoint_count: Cell::new(0),
            #[cfg(feature = "jit")]
            jit_options,
            #[cfg(feature = "jit")]
            jit_state,
            #[cfg(feature = "jit")]
            jit_check_pending: Cell::new(false),
            regex_bt_stack: Vec::new(),
            #[cfg(feature = "trace")]
            trace: false,
            #[cfg(feature = "trace")]
            current_frame: None,
        }
    }

    #[doc(hidden)]
    #[allow(missing_docs)]
    #[track_caller]
    #[inline]
    pub fn set_register_raw(&mut self, index: usize, value: crate::heap::TracedValue) {
        let rp = self.frame().rp as usize;
        self.stack.set_slot(rp + index, value);
    }

    #[track_caller]
    #[inline]
    pub(crate) fn set_register(&mut self, index: usize, value: JsValue) {
        self.set_register_raw(index, crate::heap::TracedValue::from_js_value(value));
    }

    #[doc(hidden)]
    #[allow(missing_docs)]
    #[track_caller]
    #[inline]
    pub fn get_register_slot(&self, index: usize) -> &crate::heap::TracedValue {
        let rp = self.frame().rp as usize;
        self.stack.get_slot(rp + index)
    }

    #[track_caller]
    #[inline]
    pub(crate) fn get_register(&self, index: usize) -> JsValue {
        self.get_register_slot(index).to_js_value()
    }

    /// Takes the raw [`TracedValue`] from a register, replacing it with `undefined`.
    #[track_caller]
    #[inline]
    pub(crate) fn take_register_raw(&mut self, index: usize) -> crate::heap::TracedValue {
        let rp = self.frame().rp as usize;
        self.stack.take_slot(rp + index)
    }

    /// Takes the value from a register, replacing it with `undefined`.
    #[track_caller]
    #[inline]
    pub(crate) fn take_register(&mut self, index: usize) -> JsValue {
        self.take_register_raw(index).into_js_value()
    }

    /// Set the promise capability for the current frame.
    #[track_caller]
    pub(crate) fn set_promise_capability(
        &mut self,
        promise_capability: PromiseCapability,
    ) -> JsResult<()> {
        #[cfg(debug_assertions)]
        {
            if !self.frame().code_block().is_async() {
                return Err(crate::error::PanicError::new(
                    "only async functions and modules with a top-level-await \
                    can have a promise capability",
                )
                .into());
            }
        }

        let rp = self.frame().rp as usize;
        self.stack.set_slot(
            rp + CallFrame::PROMISE_CAPABILITY_PROMISE_REGISTER_INDEX,
            crate::heap::TracedValue::from_js_value(promise_capability.promise.into()),
        );
        self.stack.set_slot(
            rp + CallFrame::PROMISE_CAPABILITY_RESOLVE_REGISTER_INDEX,
            crate::heap::TracedValue::from_js_value(promise_capability.functions.resolve.into()),
        );
        self.stack.set_slot(
            rp + CallFrame::PROMISE_CAPABILITY_REJECT_REGISTER_INDEX,
            crate::heap::TracedValue::from_js_value(promise_capability.functions.reject.into()),
        );

        Ok(())
    }

    /// Get the promise capability for the current frame.
    #[track_caller]
    pub(crate) fn get_promise_capability(&self) -> JsResult<PromiseCapability> {
        #[cfg(debug_assertions)]
        if !self.frame().code_block().is_async() {
            return Err(crate::error::PanicError::new(
                "cannot get promise capability from non-async code",
            )
            .into());
        }

        let rp = self.frame().rp as usize;
        let promise = self
            .stack
            .get_slot_checked(rp + CallFrame::PROMISE_CAPABILITY_PROMISE_REGISTER_INDEX)
            .and_then(crate::heap::TracedValue::as_object)
            .js_expect("registers must have a promise capability")?;
        let resolve = self
            .stack
            .get_slot_checked(rp + CallFrame::PROMISE_CAPABILITY_RESOLVE_REGISTER_INDEX)
            .and_then(crate::heap::TracedValue::as_object)
            .and_then(JsFunction::from_object)
            .js_expect("registers must have a resolve function")?;
        let reject = self
            .stack
            .get_slot_checked(rp + CallFrame::PROMISE_CAPABILITY_REJECT_REGISTER_INDEX)
            .and_then(crate::heap::TracedValue::as_object)
            .and_then(JsFunction::from_object)
            .js_expect("registers must have a reject function")?;

        Ok(PromiseCapability {
            promise,
            functions: ResolvingFunctions { resolve, reject },
        })
    }

    /// Get the async generator object for the current frame.
    #[track_caller]
    pub(crate) fn async_generator_object(&self) -> Option<JsObject> {
        if !self.frame().code_block().is_async_generator() {
            return None;
        }

        let rp = self.frame().rp as usize;
        self.stack
            .get_slot_checked(rp + CallFrame::ASYNC_GENERATOR_OBJECT_REGISTER_INDEX)
            .expect("registers must have an async generator object")
            .as_object()
    }

    /// Retrieves the VM frame.
    ///
    /// NOTE: When you need a `&CallFrame` alongside a mutable borrow of another
    /// `Vm` field (e.g. `stack`), use `self.vm.frames.last().expect("frame must exist")` instead
    /// so that the borrow checker can split the borrows.
    #[doc(hidden)]
    #[track_caller]
    #[inline]
    pub fn frame(&self) -> &CallFrame {
        // SAFETY: `frames` always contains at least the dummy frame.
        unsafe { self.frames.last().unwrap_unchecked() }
    }

    /// Retrieves the VM frame mutably.
    ///
    /// NOTE: When you need a `&mut CallFrame` alongside a mutable borrow of another
    /// `Vm` field (e.g. `stack`), use `self.vm.frames.last_mut().expect("frame must exist")` instead
    /// so that the borrow checker can split the borrows.
    #[doc(hidden)]
    #[track_caller]
    #[inline]
    pub fn frame_mut(&mut self) -> &mut CallFrame {
        // SAFETY: `frames` always contains at least the dummy frame.
        unsafe { self.frames.last_mut().unwrap_unchecked() }
    }

    /// Returns the active [`Realm`] of the current call frame.
    ///
    /// Exposed on [`Vm`] so internal callers can borrow `context.vm` alongside `&mut context.heap`.
    #[doc(hidden)]
    #[inline]
    pub fn realm(&self) -> &Realm {
        &self.frame().realm
    }

    /// The word other threads set their requests in, made on first use.
    pub(crate) fn requests(&mut self) -> &std::sync::Arc<sampling::Requests> {
        self.requests.get_or_insert_with(std::sync::Arc::default)
    }

    pub(crate) fn push_frame(&mut self, mut frame: CallFrame) {
        // Each function call starts with an implicit `undefined` return value.
        self.return_value.clear();

        // NOTE: We need to check if we already pushed the registers,
        //       since generator-like functions push the same call
        //       frame with pre-built stack and registers (fp and rp already set).
        if !frame.registers_already_pushed() {
            let current_stack_length = self.stack.len() as u32;
            frame.fp = current_stack_length - frame.argument_count - CallFrame::FUNCTION_PROLOGUE;

            let register_count = frame.code_block.register_count as usize;
            frame.rp = current_stack_length;
            self.stack.extend_undefined(register_count);
        }

        // Keep carrying the last active runnable in case the current callframe
        // yields.
        if frame.active_runnable.is_none() {
            let current = self.frame();
            frame.active_runnable = Lent::owned((*current.active_runnable).clone());
        }

        let current_pc = self.frame().pc;
        // SAFETY: the frame, which keeps its code block alive (it owns it, or the callee on the
        // stack does), is pushed below and popped together with this entry by `pop_frame`.
        let source_info = unsafe { Lent::lend(&frame.code_block().source_info) };
        self.shadow_stack.push_bytecode(current_pc, source_info);

        self.frames.push(frame);
        #[cfg(feature = "jit")]
        if self.jit_options.enabled {
            self.jit_check_pending.set(true);
        }
    }

    pub(crate) fn push_frame_with_stack(
        &mut self,
        frame: CallFrame,
        this: JsValue,
        function: JsValue,
    ) {
        self.stack.push(this);
        self.stack.push(function);

        self.push_frame(frame);
    }

    #[doc(hidden)]
    #[allow(missing_docs)]
    pub fn pop_frame(&mut self) -> Option<CallFrame> {
        // Don't pop the dummy frame (index 0).
        if self.frames.len() <= 1 {
            return None;
        }
        self.shadow_stack.pop();
        let popped = self.frames.pop();
        #[cfg(feature = "jit")]
        if popped.is_some() && self.jit_options.enabled {
            self.jit_check_pending.set(true);
        }
        popped
    }

    /// Handles an exception thrown at position `pc`.
    ///
    /// Returns `true` if the exception was handled, `false` otherwise.
    #[inline]
    pub(crate) fn handle_exception_at(&mut self, pc: u32) -> bool {
        let frame = self.frame_mut();
        let Some((_, handler)) = frame.code_block().find_handler(pc) else {
            return false;
        };

        let catch_address = handler.handler();
        let environment_sp = frame.env_fp + handler.environment_count;

        // Go to handler location.
        frame.pc = u32::from(catch_address);

        self.frame_mut()
            .environments
            .truncate(environment_sp as usize);

        true
    }

    #[doc(hidden)]
    #[allow(missing_docs)]
    #[inline]
    pub fn get_return_value_raw(&self) -> crate::heap::TracedValue {
        self.return_value.clone()
    }

    #[doc(hidden)]
    #[allow(missing_docs)]
    #[inline]
    pub fn set_return_value_raw(&mut self, value: crate::heap::TracedValue) {
        drop(self.return_value.replace(value));
    }

    #[inline]
    pub(crate) fn take_return_value_raw(&mut self) -> crate::heap::TracedValue {
        self.return_value.take()
    }

    #[inline]
    pub(crate) fn get_return_value(&self) -> JsValue {
        self.return_value.to_js_value()
    }

    #[inline]
    pub(crate) fn set_return_value(&mut self, value: JsValue) {
        self.set_return_value_raw(crate::heap::TracedValue::from_js_value(value));
    }

    #[inline]
    pub(crate) fn take_return_value(&mut self) -> JsValue {
        self.take_return_value_raw().into_js_value()
    }
}

impl Context {
    /// A safe point: throws, uncatchably, when the host has asked for what is running to stop —
    /// and clears the request, so what runs next runs — and takes the sample of the stack a
    /// profiler asked for. Nothing asked costs one relaxed load.
    #[doc(hidden)]
    #[inline]
    pub fn check_interrupt(&mut self) -> JsResult<()> {
        if let Some(requests) = &self.vm.requests
            && requests.flags.load(std::sync::atomic::Ordering::Relaxed) != 0
        {
            return self.serve_requests();
        }
        Ok(())
    }

    /// The error for a call past the recursion or stack limits, as V8 words it.
    #[cold]
    #[inline(never)]
    fn stack_overflow() -> JsError {
        JsNativeError::range()
            .with_message("Maximum call stack size exceeded")
            .into()
    }

    /// The error thrown when live heap + tracked external bytes remain above `heap_size_limit`
    /// even after a full garbage collection.
    #[cold]
    #[inline(never)]
    pub(crate) fn heap_limit_exceeded() -> JsError {
        JsNativeError::range()
            .with_message("Heap memory limit exceeded")
            .into()
    }

    /// Enforces `heap_size_limit` at a valid GC safepoint (where all live JIT stack roots are
    /// registered and any TLAB bump window has been synced). Runs a full GC when usage exceeds
    /// the limit and sets `Requests::HEAP_LIMIT` so the next safepoint throws zero-GC.
    #[doc(hidden)]
    #[inline]
    pub fn enforce_heap_limit_at_gc_safepoint(&mut self) {
        let Some(limit) = self.vm.runtime_limits.heap_size_limit() else {
            return;
        };
        let used = self
            .heap
            .stats()
            .live_bytes
            .saturating_add(boa_heap::thread_external_bytes());
        if used <= limit {
            return;
        }
        self.collect_heap();
        let after = self
            .heap
            .stats()
            .live_bytes
            .saturating_add(boa_heap::thread_external_bytes());
        if after > limit {
            self.vm
                .requests()
                .flags
                .fetch_or(sampling::HEAP_LIMIT, std::sync::atomic::Ordering::Relaxed);
        }
    }

    /// Checks whether the configured optional `heap_size_limit` has been exceeded.
    ///
    /// Zero-cost fast path when no limit is configured. When exceeded, runs a full GC first so
    /// reclaimable garbage never triggers a spurious OOM error.
    #[inline]
    pub(crate) fn check_heap_limit(&mut self) -> JsResult<()> {
        let Some(limit) = self.vm.runtime_limits.heap_size_limit() else {
            return Ok(());
        };
        let used = self
            .heap
            .stats()
            .live_bytes
            .saturating_add(boa_heap::thread_external_bytes());
        if used <= limit {
            return Ok(());
        }
        self.collect_heap();
        let after = self
            .heap
            .stats()
            .live_bytes
            .saturating_add(boa_heap::thread_external_bytes());
        if after > limit {
            return Err(Self::heap_limit_exceeded());
        }
        Ok(())
    }

    /// Checks if we haven't exceeded the defined runtime limits.
    #[inline]
    pub(crate) fn check_runtime_limits(&mut self) -> JsResult<()> {
        self.check_interrupt()?;
        if self.runtime_limits_exceeded() {
            return Err(Self::stack_overflow());
        }
        self.check_heap_limit()
    }

    /// Whether a call now would pass the recursion, native stack or stack size limit, which
    /// `check_runtime_limits` throws a `RangeError` for.
    #[inline]
    pub(crate) fn runtime_limits_exceeded(&self) -> bool {
        // Must throw if the number of recursive calls exceeds the defined limit.
        //
        // `host_call_depth` accounts for nested host calls that re-enter the VM by invoking
        // `Context::run()` recursively (for example, accessor calls).
        // Subtract 1 to exclude the dummy frame at index 0.
        //
        // These throw what V8 throws, a `RangeError` JavaScript can catch (code probes how deep
        // it may recurse with `try { recurse() } catch {}`); the limits keep the native stack
        // safe all the same, since only the host calls nest on it.
        let recursion_depth = (self.vm.frames.len() - 1).saturating_add(self.vm.host_call_depth);
        if self.vm.runtime_limits.recursion_limit() <= recursion_depth {
            return true;
        }
        // Must throw if nested runs of the interpreter have taken too much native stack.
        if self.vm.run_depth > 1
            && self
                .vm
                .native_stack_base
                .saturating_sub(native_stack_position())
                > self.vm.runtime_limits.native_stack_limit()
        {
            return true;
        }
        // Must throw if the stack size exceeds the configured limit or approaches the reserved guard.
        let stack_len = self.vm.stack.len();
        if self.vm.runtime_limits.stack_size_limit() <= stack_len
            || self.vm.stack.soft_limit_slots() <= stack_len
        {
            return true;
        }

        false
    }
}

/// Where the native stack is now: the address of a local. The stack grows down on every
/// platform Boa runs on, so what a nested call has taken is the base minus this.
#[inline(never)]
#[doc(hidden)]
#[allow(missing_docs)]
pub fn native_stack_position() -> usize {
    let marker = 0u8;
    std::hint::black_box(&raw const marker) as usize
}
