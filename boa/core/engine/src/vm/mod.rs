//! Boa's ECMAScript Virtual Machine
//!
//! The Virtual Machine (VM) handles generating instructions, then executing them.
//! This module will provide an instruction set for the AST to use, various traits,
//! plus an interpreter to execute those instructions

#[cfg(feature = "trace")]
use crate::sys::time::Instant;
use crate::{
    Context, JsError, JsExpect, JsNativeError, JsObject, JsResult, JsString, JsValue, Module,
    builtins::promise::{PromiseCapability, ResolvingFunctions},
    environments::EnvironmentStack,
    object::JsFunction,
    object::shape::{WeakShape, slot::Slot},
    realm::Realm,
    script::{HeapScript, Script},
    vm::opcode::{OPCODE_HANDLERS, OPCODE_HANDLERS_BUDGET},
    vm::shadow_stack::ErrorStack,
};
use boa_heap::Trace;
#[allow(unused_imports)]
pub(crate) use opcode::{Instruction, InstructionIterator, Opcode};
use shadow_stack::ShadowStack;
use std::{future::Future, ops::ControlFlow, path::Path, pin::Pin, task};

pub use options::{DeoptStress, GcZeal, HeapOptions, HeapOptionsGuard, TierMode};
pub use runtime_limits::RuntimeLimits;
pub use sampling::{JsProfile, ProfileSnapshot, SampleHandle};
pub(crate) use {
    call_frame::CallFrameFlags,
    code_block::{
        ArrayLiteralElement, ArrayLiteralSite, CodeBlockFlags, Constant, Handler, LazyCode,
        ObjectLiteralSite, create_function_object, create_function_object_fast,
    },
    completion_record::CompletionRecord,
    frame::JsStack,
    inline_cache::InlineCache,
    sfi::SharedFunctionInfo,
};
pub use {
    call_frame::{CallFrame, GeneratorResumeKind},
    code_block::CodeBlock,
    source_info::{NativeSourceInfo, SourcePath},
};

pub(crate) use call_frame::Lent;
pub(crate) use code_block::GlobalFunctionBinding;

mod call_frame;
mod code_block;
mod completion_record;
pub(crate) mod frame;
mod inline_cache;
pub(crate) mod options;
mod runtime_limits;
pub(crate) mod sfi;

#[cfg(feature = "jit")]
mod jit_compat;
pub(crate) mod opcode;
pub(crate) mod sampling;
pub(crate) mod shadow_stack;
#[cfg(feature = "jit")]
pub use jit_compat::{
    JitOptions, JitStats, JitUnavailable, jit_unavailable, object_layout_checked,
};
#[cfg(feature = "flowgraph")]
pub mod flowgraph;
pub(crate) mod source_info;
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
    pub(crate) frames: Vec<CallFrame>,

    pub(crate) stack: JsStack,

    pub(crate) return_value: crate::heap::TracedValue,

    /// When an error is thrown, the pending exception is set.
    ///
    /// If we throw an empty exception ([`None`]), this means that `return()` was called on a generator,
    /// propagating though the exception handlers and executing the finally code (if any).
    ///
    /// See [`ReThrow`](crate::vm::Opcode::ReThrow) and [`ReThrow`](crate::vm::Opcode::Exception) opcodes.
    ///
    /// This eliminates the conversion between [`crate::JsNativeError`] and [`crate::JsValue`] if not needed.
    pub(crate) pending_exception: Option<JsError>,
    pub(crate) runtime_limits: RuntimeLimits,

    /// What other threads ask of what is running: to stop
    /// ([`Context::interrupt_handle`](crate::Context::interrupt_handle)), or for a sample of the
    /// stack ([`Context::sample_handle`](crate::Context::sample_handle)). Made when a handle is
    /// first asked for.
    pub(crate) requests: Option<std::sync::Arc<sampling::Requests>>,

    /// Counts the samples asked for, once a profile is started
    /// ([`Context::start_js_profile`](crate::Context::start_js_profile)).
    pub(crate) sampler: Option<Box<sampling::Sampler>>,

    /// This is used to assign a native (rust) function as the active function,
    /// because we don't push a frame for them.
    pub(crate) native_active_function: Option<JsObject>,

    /// Number of nested host calls that re-enter the VM via `Context::run()`.
    ///
    /// This is incremented by high-level host entry points such as
    /// [`JsObject::call`](crate::object::JsObject::call) and
    /// [`JsObject::construct`](crate::object::JsObject::construct).
    pub(crate) host_call_depth: usize,

    /// Where `prototype` is in the last shared shape of a constructor that `function_construct`
    /// read it from: the shape (weakly held) and the slot of the data property.
    pub(crate) construct_prototype_slot: Option<(WeakShape, Slot)>,

    /// How many runs of the interpreter are nested on the native stack.
    pub(crate) run_depth: usize,

    /// Where the native stack was when the outermost run started.
    pub(crate) native_stack_base: usize,

    pub(crate) shadow_stack: ShadowStack,

    /// Explicit [`boa_heap`] roots held on the VM stack during incremental J1 migration.
    pub(crate) heap_roots: Vec<boa_heap::CellPtr>,

    /// The JIT's runtime options.
    #[cfg(feature = "jit")]
    pub(crate) jit_options: JitOptions,

    #[cfg(feature = "trace")]
    pub(crate) trace: bool,
    #[cfg(feature = "trace")]
    pub(crate) current_frame: Option<*const CallFrame>,
}

/// Arguments popped off the [`Stack`]: inline when there are few, else in a `Vec`.
#[derive(Debug)]
#[cfg_attr(feature = "jsvalue-enum", allow(variant_size_differences))]
pub(crate) enum PoppedArguments {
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
#[derive(Debug, Clone, Trace)]
pub(crate) enum HeapActiveRunnable {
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
        Self {
            frames,
            stack: JsStack::new(),
            return_value: crate::heap::TracedValue::undefined(),
            pending_exception: None,
            runtime_limits: RuntimeLimits::default(),
            requests: None,
            sampler: None,
            native_active_function: None,
            host_call_depth: 0,
            construct_prototype_slot: None,
            run_depth: 0,
            native_stack_base: 0,
            shadow_stack: ShadowStack::default(),
            heap_roots: Vec::new(),
            #[cfg(feature = "jit")]
            jit_options: JitOptions::from_env(),
            #[cfg(feature = "trace")]
            trace: false,
            #[cfg(feature = "trace")]
            current_frame: None,
        }
    }

    #[track_caller]
    #[inline]
    pub(crate) fn set_register_raw(&mut self, index: usize, value: crate::heap::TracedValue) {
        let rp = self.frame().rp as usize;
        self.stack.set_slot(rp + index, value);
    }

    #[track_caller]
    #[inline]
    pub(crate) fn set_register(&mut self, index: usize, value: JsValue) {
        self.set_register_raw(index, crate::heap::TracedValue::from_js_value(value));
    }

    #[track_caller]
    #[inline]
    pub(crate) fn get_register_slot(&self, index: usize) -> &crate::heap::TracedValue {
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
    #[track_caller]
    #[inline]
    pub(crate) fn frame(&self) -> &CallFrame {
        // SAFETY: `frames` always contains at least the dummy frame.
        unsafe { self.frames.last().unwrap_unchecked() }
    }

    /// Retrieves the VM frame mutably.
    ///
    /// NOTE: When you need a `&mut CallFrame` alongside a mutable borrow of another
    /// `Vm` field (e.g. `stack`), use `self.vm.frames.last_mut().expect("frame must exist")` instead
    /// so that the borrow checker can split the borrows.
    #[track_caller]
    #[inline]
    pub(crate) fn frame_mut(&mut self) -> &mut CallFrame {
        // SAFETY: `frames` always contains at least the dummy frame.
        unsafe { self.frames.last_mut().unwrap_unchecked() }
    }

    /// Returns the active [`Realm`] of the current call frame.
    ///
    /// Exposed on [`Vm`] so internal callers can borrow `context.vm` alongside `&mut context.heap`.
    #[inline]
    pub(crate) fn realm(&self) -> &Realm {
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

    pub(crate) fn pop_frame(&mut self) -> Option<CallFrame> {
        // Don't pop the dummy frame (index 0).
        if self.frames.len() <= 1 {
            return None;
        }
        self.shadow_stack.pop();
        self.frames.pop()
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

    #[inline]
    pub(crate) fn get_return_value_raw(&self) -> crate::heap::TracedValue {
        self.return_value.clone()
    }

    #[inline]
    pub(crate) fn set_return_value_raw(&mut self, value: crate::heap::TracedValue) {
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
#[allow(clippy::print_stdout)]
#[cfg(feature = "trace")]
impl Context {
    const COLUMN_WIDTH: usize = 26;
    const TIME_COLUMN_WIDTH: usize = Self::COLUMN_WIDTH / 2;
    const OPCODE_COLUMN_WIDTH: usize = Self::COLUMN_WIDTH;
    const OPERAND_COLUMN_WIDTH: usize = Self::COLUMN_WIDTH;
    const NUMBER_OF_COLUMNS: usize = 4;

    pub(crate) fn trace_call_frame(&self) {
        let frame = self.vm.frame();
        let msg = if self.vm.frames.is_empty() {
            " VM Start ".to_string()
        } else {
            format!(
                " Call Frame '{}'{} ",
                frame.code_block().name().to_std_string_escaped(),
                if frame.code_block().name().is_empty() {
                    format!(" [anon#{}]", frame.code_block().debug_id)
                } else {
                    String::new()
                }
            )
        };

        // Only print a functions compiled output if it has not been printed already
        if !frame.code_block.traced.get() {
            println!("{}", frame.code_block());
            frame.code_block.traced.set(true);
        }
        println!(
            "{msg:-^width$}",
            width = Self::COLUMN_WIDTH * Self::NUMBER_OF_COLUMNS - 10
        );
        println!(
            "{:<TIME_COLUMN_WIDTH$} {:<OPCODE_COLUMN_WIDTH$} {:<OPERAND_COLUMN_WIDTH$} Stack\n",
            "Time",
            "Opcode",
            "Operands",
            TIME_COLUMN_WIDTH = Self::TIME_COLUMN_WIDTH,
            OPCODE_COLUMN_WIDTH = Self::OPCODE_COLUMN_WIDTH,
            OPERAND_COLUMN_WIDTH = Self::OPERAND_COLUMN_WIDTH,
        );
    }

    fn trace_execute_instruction<F>(
        &mut self,
        f: F,
        opcode: Opcode,
    ) -> ControlFlow<CompletionRecord>
    where
        F: FnOnce(&mut Context, Opcode) -> ControlFlow<CompletionRecord>,
    {
        if self.vm.current_frame != Some(self.vm.frame()) {
            println!();
            self.trace_call_frame();
            self.vm.current_frame = Some(self.vm.frame());
        }
        let frame = self.vm.frame();
        let (instruction, _) = frame
            .code_block
            .bytecode
            .next_instruction(frame.pc as usize);
        let operands = self
            .vm
            .frame()
            .code_block()
            .instruction_operands(&instruction);

        let instant = Instant::now();
        let result = self.execute_instruction(f, opcode);
        let duration = instant.elapsed();

        let stack = self
            .vm
            .stack
            .display_trace(self.vm.frame(), self.vm.frames.len() - 1);

        println!(
            "{:<TIME_COLUMN_WIDTH$} {:<OPCODE_COLUMN_WIDTH$} {operands:<OPERAND_COLUMN_WIDTH$} {stack}",
            format!("{}μs", duration.as_micros()),
            opcode.as_str().to_string(),
            TIME_COLUMN_WIDTH = Self::TIME_COLUMN_WIDTH,
            OPCODE_COLUMN_WIDTH = Self::OPCODE_COLUMN_WIDTH,
            OPERAND_COLUMN_WIDTH = Self::OPERAND_COLUMN_WIDTH,
        );

        result
    }
}

impl Context {
    fn execute_instruction<F>(&mut self, f: F, opcode: Opcode) -> ControlFlow<CompletionRecord>
    where
        F: FnOnce(&mut Context, Opcode) -> ControlFlow<CompletionRecord>,
    {
        f(self, opcode)
    }

    fn execute_one<F>(&mut self, f: F, opcode: Opcode) -> ControlFlow<CompletionRecord>
    where
        F: FnOnce(&mut Context, Opcode) -> ControlFlow<CompletionRecord>,
    {
        #[cfg(feature = "fuzz")]
        {
            use crate::error::EngineError;
            if self.instructions_remaining == 0 {
                return ControlFlow::Break(CompletionRecord::Throw(
                    EngineError::NoInstructionsRemain.into(),
                ));
            }
            self.instructions_remaining -= 1;
        }

        #[cfg(feature = "trace")]
        if self.vm.trace || self.vm.frame().code_block.traceable() {
            self.trace_execute_instruction(f, opcode)
        } else {
            self.execute_instruction(f, opcode)
        }

        #[cfg(not(feature = "trace"))]
        self.execute_instruction(f, opcode)
    }

    fn handle_error(&mut self, mut err: JsError) -> ControlFlow<CompletionRecord> {
        // Capture the backtrace early, before any exception handler check,
        // so that errors caught by internal handlers (e.g. async module
        // evaluation) still carry source position information.
        if err.backtrace.is_none() {
            err.backtrace = Some(
                self.vm
                    .shadow_stack
                    .take(self.vm.runtime_limits.backtrace_limit(), self.vm.frame().pc),
            );
        }

        // If we hit the execution step limit, bubble up the error to the
        // (Rust) caller instead of trying to handle as an exception.
        if !err.is_catchable() {
            let mut frame = None;
            let mut env_fp = self.vm.frame().environments.len();
            loop {
                if self.vm.frame().exit_early() {
                    break;
                }

                env_fp = self.vm.frame().env_fp as usize;

                let Some(f) = self.vm.pop_frame() else {
                    break;
                };
                frame = Some(f);
            }
            self.vm.frame_mut().environments.truncate(env_fp);
            if let Some(frame) = frame {
                self.vm.stack.truncate_to_frame(&frame);
            }
            return ControlFlow::Break(CompletionRecord::Throw(err));
        }

        if let Some(native) = err.as_native_mut()
            && let ErrorStack::Position(position) = &mut native.stack.0
        {
            let backtrace = self.vm.shadow_stack.take_and_push(
                self.vm.runtime_limits.backtrace_limit(),
                self.vm.frame().pc,
                position.clone(),
            );
            native.stack.0 = ErrorStack::Backtrace(backtrace);
        }

        // Note: -1 because we increment after fetching the opcode.
        let pc = self.vm.frame().pc.saturating_sub(1);
        if self.vm.handle_exception_at(pc) {
            self.vm.pending_exception = Some(err);
            return ControlFlow::Continue(());
        }

        // Inject realm before crossing the function boundary
        let err = err.inject_realm(self.realm().clone());

        self.vm.pending_exception = Some(err);
        self.handle_throw()
    }

    fn handle_return(&mut self) -> ControlFlow<CompletionRecord> {
        let exit_early = self.vm.frame().exit_early();
        let frame = self.vm.frames.last().expect("frame must exist");
        self.vm.stack.truncate_to_frame(frame);

        let result = self.vm.take_return_value_raw();
        if exit_early {
            return ControlFlow::Break(CompletionRecord::Return(result.into_js_value()));
        }

        self.vm.stack.push_raw(result);
        self.vm.pop_frame().expect("frame must exist");
        ControlFlow::Continue(())
    }

    fn handle_yield(&mut self) -> ControlFlow<CompletionRecord> {
        let result = self.vm.take_return_value_raw();
        if self.vm.frame().exit_early() {
            return ControlFlow::Break(CompletionRecord::Normal(result.into_js_value()));
        }

        self.vm.stack.push_raw(result);
        self.vm.pop_frame().expect("frame must exist");
        ControlFlow::Continue(())
    }

    fn handle_throw(&mut self) -> ControlFlow<CompletionRecord> {
        if self
            .vm
            .pending_exception
            .as_ref()
            .is_some_and(|err| err.backtrace.is_none())
        {
            let pc = self.vm.frames.last().expect("frame must exist").pc;
            let limit = self.vm.runtime_limits.backtrace_limit();
            let backtrace = self.vm.shadow_stack.take(limit, pc);
            self.vm
                .pending_exception
                .as_mut()
                .expect("pending exception must exist")
                .backtrace = Some(backtrace);
        }

        let mut env_fp = self.vm.frame().env_fp;
        if self.vm.frame().exit_early() {
            self.vm.frame_mut().environments.truncate(env_fp as usize);
            let frame = self.vm.frames.last().expect("frame must exist");
            self.vm.stack.truncate_to_frame(frame);
            return ControlFlow::Break(CompletionRecord::Throw(
                self.vm
                    .pending_exception
                    .take()
                    .expect("Err must exist for a CompletionType::Throw"),
            ));
        }

        let mut frame = self.vm.pop_frame().expect("frame must exist");

        loop {
            env_fp = self.vm.frame().env_fp;
            let pc = self.vm.frame().pc;
            let exit_early = self.vm.frame().exit_early();

            if self.vm.handle_exception_at(pc) {
                return ControlFlow::Continue(());
            }

            if exit_early {
                return ControlFlow::Break(CompletionRecord::Throw(
                    self.vm
                        .pending_exception
                        .take()
                        .expect("Err must exist for a CompletionType::Throw"),
                ));
            }

            let Some(f) = self.vm.pop_frame() else {
                break;
            };
            frame = f;
        }
        self.vm.frame_mut().environments.truncate(env_fp as usize);
        self.vm.stack.truncate_to_frame(&frame);
        ControlFlow::Continue(())
    }

    /// Runs the current frame to completion, yielding to the caller each time `budget`
    /// "clock cycles" have passed.
    #[allow(clippy::future_not_send)]
    pub(crate) async fn run_async_with_budget(&mut self, budget: u32) -> CompletionRecord {
        let mut runtime_budget: u32 = budget;

        while let Some(byte) = self
            .vm
            .frame()
            .code_block
            .bytecode
            .bytes
            .get(self.vm.frame().pc as usize)
        {
            let opcode = Opcode::decode(*byte);

            match self.execute_one(
                |context, opcode| {
                    let frame = context.vm.frame();
                    let pc = frame.pc as usize;

                    OPCODE_HANDLERS_BUDGET[opcode as usize](context, pc, &mut runtime_budget)
                },
                opcode,
            ) {
                ControlFlow::Continue(()) => {
                    if self.heap.should_collect() {
                        let _ = self.collect_heap_auto();
                    }
                }
                ControlFlow::Break(value) => return value,
            }

            if runtime_budget == 0 {
                runtime_budget = budget;
                yield_now().await;
            }
        }

        CompletionRecord::Throw(JsError::from_native(JsNativeError::error()))
    }

    pub(crate) fn run(&mut self) -> CompletionRecord {
        // The outermost run is where the native stack a script takes is counted from, and
        // samples asked for before it are not its own.
        if self.vm.run_depth == 0 {
            self.vm.native_stack_base = native_stack_position();
            self.drop_idle_samples();
        }
        self.vm.run_depth += 1;
        let record = self.run_loop();
        self.vm.run_depth -= 1;
        record
    }

    fn run_loop(&mut self) -> CompletionRecord {
        while let Some(byte) = self
            .vm
            .frame()
            .code_block
            .bytecode
            .bytes
            .get(self.vm.frame().pc as usize)
        {
            let opcode = Opcode::decode(*byte);

            match self.execute_one(
                |context, opcode| {
                    let frame = context.vm.frame();
                    let pc = frame.pc as usize;

                    OPCODE_HANDLERS[opcode as usize](context, pc)
                },
                opcode,
            ) {
                ControlFlow::Continue(()) => {
                    if self.heap.should_collect() {
                        let _ = self.collect_heap_auto();
                    }
                }
                ControlFlow::Break(value) => return value,
            }
        }

        CompletionRecord::Throw(JsError::from_native(JsNativeError::error()))
    }

    /// A safe point: throws, uncatchably, when the host has asked for what is running to stop —
    /// and clears the request, so what runs next runs — and takes the sample of the stack a
    /// profiler asked for. Nothing asked costs one relaxed load.
    #[inline]
    pub(crate) fn check_interrupt(&mut self) -> JsResult<()> {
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

    /// Checks if we haven't exceeded the defined runtime limits.
    #[inline]
    pub(crate) fn check_runtime_limits(&mut self) -> JsResult<()> {
        self.check_interrupt()?;
        if self.runtime_limits_exceeded() {
            return Err(Self::stack_overflow());
        }
        Ok(())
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
pub(crate) fn native_stack_position() -> usize {
    let marker = 0u8;
    std::hint::black_box(&raw const marker) as usize
}

/// Yields once to the executor.
fn yield_now() -> impl Future<Output = ()> {
    struct YieldNow(bool);

    impl Future for YieldNow {
        type Output = ();

        fn poll(mut self: Pin<&mut Self>, cx: &mut task::Context<'_>) -> task::Poll<Self::Output> {
            if self.0 {
                task::Poll::Ready(())
            } else {
                self.0 = true;
                cx.waker().wake_by_ref();
                task::Poll::Pending
            }
        }
    }

    YieldNow(false)
}
