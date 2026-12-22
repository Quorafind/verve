//! T0 bytecode interpreter loop, tiering budget safepoints, and completion handlers (JIT v2 J4).
//!
//! Replaces the legacy 256-entry indirect function-pointer dispatch table and per-instruction
//! `heap.should_collect()` poll with a single direct-match loop driven by back-edge (`JumpLoop`)
//! and return-edge tiering budgets.

#![cfg_attr(not(test), forbid(clippy::unwrap_used))]
#![allow(clippy::inline_always)]

use std::{future::Future, ops::ControlFlow, pin::Pin, task};

#[cfg(feature = "trace")]
use crate::sys::time::Instant;
use crate::{
    Context, JsError, JsNativeError, JsResult,
    vm::{
        CallFrame, CompletionRecord, Opcode, native_stack_position,
        opcode::{dispatch_opcode, dispatch_opcode_budget, dispatch_opcode_outline},
        shadow_stack::ErrorStack,
    },
};

/// Default bytecode-byte budget before entering [`Context::tiering_safepoint`].
pub const INITIAL_TIERING_BUDGET: i32 = 2048;

#[allow(clippy::print_stdout)]
#[cfg(feature = "trace")]
impl Context {
    const COLUMN_WIDTH: usize = 26;
    const TIME_COLUMN_WIDTH: usize = Self::COLUMN_WIDTH / 2;
    const OPCODE_COLUMN_WIDTH: usize = Self::COLUMN_WIDTH;
    const OPERAND_COLUMN_WIDTH: usize = Self::COLUMN_WIDTH;
    const NUMBER_OF_COLUMNS: usize = 4;

    pub fn trace_call_frame(&self) {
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
        let result = f(self, opcode);
        let duration = instant.elapsed();

        let stack = self
            .vm
            .stack
            .display_trace(self.vm.frame(), self.vm.frames.len() - 1);

        println!(
            "{:<TIME_COLUMN_WIDTH$} {:<OPCODE_COLUMN_WIDTH$} {operands:<OPERAND_COLUMN_WIDTH$} {stack}",
            format!("{}μs", duration.as_micros()),
            opcode.as_str(),
            TIME_COLUMN_WIDTH = Self::TIME_COLUMN_WIDTH,
            OPCODE_COLUMN_WIDTH = Self::OPCODE_COLUMN_WIDTH,
            OPERAND_COLUMN_WIDTH = Self::OPERAND_COLUMN_WIDTH,
        );

        result
    }
}

impl Context {
    #[inline(always)]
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
            if self.instructions_remaining != usize::MAX {
                self.instructions_remaining -= 1;
            }
        }

        #[cfg(feature = "trace")]
        if self.vm.trace || self.vm.frame().code_block.traceable() {
            return self.trace_execute_instruction(f, opcode);
        }

        f(self, opcode)
    }

    /// Cold safepoint entered when the tiering budget expires on a loop back-edge or function
    /// return: polls host interrupts/samples, runs GC if due, and resets the budget.
    #[cold]
    #[inline(never)]
    pub fn tiering_safepoint(&mut self) -> JsResult<()> {
        self.vm
            .safepoint_count
            .set(self.vm.safepoint_count.get().wrapping_add(1));
        self.vm.tiering_budget.set(INITIAL_TIERING_BUDGET);
        #[cfg(feature = "jit")]
        if self.vm.jit_options.enabled {
            self.vm.jit_check_pending.set(true);
        }
        self.check_interrupt()?;
        if self.heap.should_collect() {
            let _ = self.collect_heap_auto();
        }
        self.check_heap_limit()?;
        Ok(())
    }

    pub fn handle_error(&mut self, mut err: JsError) -> ControlFlow<CompletionRecord> {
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

        // Inject realm before crossing the function boundary.
        let err = err.inject_realm(self.realm().clone());

        self.vm.pending_exception = Some(err);
        self.handle_throw()
    }

    #[inline(always)]
    pub fn handle_return(&mut self) -> ControlFlow<CompletionRecord> {
        let frame = self.vm.frames.last().expect("frame must exist");
        let exit_early = frame.exit_early();
        let ret_dst = frame.ret_dst;
        let return_cost = frame.code_block.bytecode.bytes.len().clamp(1, 256) as i32;
        let budget_expired = if let Some(fb) = frame.feedback.get() {
            if crate::vm::feedback::FeedbackVector::deduct_budget(fb, return_cost) {
                crate::vm::feedback::FeedbackVector::increment_ticks(fb);
                crate::vm::feedback::FeedbackVector::reset_budget(fb, INITIAL_TIERING_BUDGET);
                true
            } else {
                false
            }
        } else {
            let remaining = self.vm.tiering_budget.get() - return_cost;
            if remaining <= 0 {
                true
            } else {
                self.vm.tiering_budget.set(remaining);
                false
            }
        };
        self.vm.stack.truncate_to_frame(frame);

        let result = self.vm.take_return_value_raw();
        if exit_early {
            return ControlFlow::Break(CompletionRecord::Return(result.into_js_value()));
        }

        if ret_dst == CallFrame::LEGACY_STACK_RET {
            self.vm.stack.push_raw(result);
            self.vm.pop_frame().expect("frame must exist");
        } else {
            self.vm.pop_frame().expect("frame must exist");
            if ret_dst != CallFrame::DISCARD_RET {
                self.vm.set_register_raw(ret_dst as usize, result);
            }
        }

        if budget_expired && let Err(err) = self.tiering_safepoint() {
            return self.handle_error(err);
        }
        ControlFlow::Continue(())
    }

    #[inline(always)]
    pub fn handle_yield(&mut self) -> ControlFlow<CompletionRecord> {
        let result = self.vm.take_return_value_raw();
        let frame = self.vm.frame();
        if frame.exit_early() {
            return ControlFlow::Break(CompletionRecord::Normal(result.into_js_value()));
        }

        let ret_dst = frame.ret_dst;
        if ret_dst == CallFrame::LEGACY_STACK_RET {
            self.vm.stack.push_raw(result);
            self.vm.pop_frame().expect("frame must exist");
        } else {
            self.vm.pop_frame().expect("frame must exist");
            if ret_dst != CallFrame::DISCARD_RET {
                self.vm.set_register_raw(ret_dst as usize, result);
            }
        }
        ControlFlow::Continue(())
    }

    pub fn handle_throw(&mut self) -> ControlFlow<CompletionRecord> {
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
            // The caller is suspended just past the call that threw, so its `pc` is where the
            // next instruction starts: -1 to look in the call itself. Looking at `pc` misses a
            // handler whose range ends with the call (an async function whose body ends with a
            // call whose value is discarded never rejected its promise) and finds one whose
            // range starts right after it.
            let pc = self.vm.frame().pc.saturating_sub(1);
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
    pub async fn run_async_with_budget(&mut self, budget: u32) -> CompletionRecord {
        let mut runtime_budget: u32 = budget;

        while let Some(&byte) = self
            .vm
            .frame()
            .code_block
            .bytecode
            .bytes
            .get(self.vm.frame().pc as usize)
        {
            let opcode = Opcode::decode(byte);

            match self.execute_one(
                |context, opcode| {
                    let pc = context.vm.frame().pc as usize;
                    dispatch_opcode_budget(context, opcode, pc, &mut runtime_budget)
                },
                opcode,
            ) {
                ControlFlow::Continue(()) => {
                    if self.heap.zeal().is_some() && self.heap.should_collect() {
                        let _ = self.collect_heap_auto();
                    }
                }
                ControlFlow::Break(value) => return value,
            }

            if runtime_budget == 0 {
                runtime_budget = budget;
                if self.heap.should_collect() {
                    let _ = self.collect_heap_auto();
                }
                if let Err(err) = self.check_heap_limit()
                    && let ControlFlow::Break(value) = self.handle_error(err)
                {
                    return value;
                }
                yield_now().await;
            }
        }

        CompletionRecord::Throw(JsError::from_native(JsNativeError::error()))
    }

    pub fn run(&mut self) -> CompletionRecord {
        // The outermost run is where the native stack a script takes is counted from, and
        // samples asked for before it are not its own.
        if self.vm.run_depth == 0 {
            self.vm.native_stack_base = native_stack_position();
            self.drop_idle_samples();
        }
        self.vm.run_depth += 1;
        let record = if self.heap.zeal().is_some() {
            self.run_loop_zeal()
        } else {
            self.run_loop_fast()
        };
        self.vm.run_depth -= 1;
        if self.vm.run_depth == 0 && self.heap.should_collect() {
            let _ = self.collect_heap_auto();
        }
        record
    }

    /// Hot T0 interpreter loop: single direct-match dispatch with zero per-instruction GC polling.
    fn run_loop_fast(&mut self) -> CompletionRecord {
        #[cfg(feature = "jit")]
        if self.vm.jit_options.enabled {
            self.vm.jit_check_pending.set(true);
        }
        #[cfg_attr(not(feature = "jit"), allow(clippy::while_let_loop))]
        loop {
            #[cfg(feature = "jit")]
            if self.vm.jit_check_pending.replace(false)
                && let Some(flow) = (crate::vm::jit::hooks().try_enter_t1)(self)
            {
                match flow {
                    ControlFlow::Break(value) => return value,
                    ControlFlow::Continue(()) => continue,
                }
            }
            let Some(&byte) = self
                .vm
                .frame()
                .code_block
                .bytecode
                .bytes
                .get(self.vm.frame().pc as usize)
            else {
                break;
            };
            let opcode = Opcode::decode(byte);
            let res = self.execute_one(
                |context, opcode| {
                    let pc = context.vm.frame().pc as usize;
                    dispatch_opcode(context, opcode, pc)
                },
                opcode,
            );
            if let ControlFlow::Break(value) = res {
                return value;
            }
        }

        CompletionRecord::Throw(JsError::from_native(JsNativeError::error()))
    }

    /// Zeal stress loop checking `heap.should_collect()` after every bytecode instruction when
    /// `BOA_GC_ZEAL` is enabled.
    #[cold]
    #[inline(never)]
    fn run_loop_zeal(&mut self) -> CompletionRecord {
        #[cfg(feature = "jit")]
        if self.vm.jit_options.enabled {
            self.vm.jit_check_pending.set(true);
        }
        #[cfg_attr(not(feature = "jit"), allow(clippy::while_let_loop))]
        loop {
            #[cfg(feature = "jit")]
            if self.vm.jit_check_pending.replace(false)
                && let Some(flow) = (crate::vm::jit::hooks().try_enter_t1)(self)
            {
                match flow {
                    ControlFlow::Break(value) => return value,
                    ControlFlow::Continue(()) => continue,
                }
            }
            let Some(&byte) = self
                .vm
                .frame()
                .code_block
                .bytecode
                .bytes
                .get(self.vm.frame().pc as usize)
            else {
                break;
            };
            let opcode = Opcode::decode(byte);
            match self.execute_one(
                |context, opcode| {
                    let pc = context.vm.frame().pc as usize;
                    dispatch_opcode_outline(context, opcode, pc)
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
