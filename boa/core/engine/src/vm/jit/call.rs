//! `Call` of a compiled ordinary function, without the interpreter's generic call path.
//!
//! The interpreter's `Call` asks the callee's internal method to call it, which answers what is
//! left to do and is resolved: for an ordinary function that ends in
//! [`enter_ordinary_function`], which pushes the frame. Here compiled code asks for that
//! directly, when the callee is such a function with compiled code: the frame, `this`, the
//! environments and the shadow stack are the interpreter's own. Then it runs the callee's
//! compiled code at once ([`run_callee`]), nested on the native stack, instead of returning to
//! `finish` and `run_callees` to look the code up again. Anything else (a native or a
//! bound function, a proxy, a class constructor, code not compiled yet, a limit about to be
//! passed, an interrupt or a sample asked for) is left to `jit_step`, which does what the
//! interpreter does.

use std::{
    panic::{AssertUnwindSafe, catch_unwind},
    rc::Rc,
};

use crate::{
    Context, JsObject,
    builtins::function::{
        FunctionParts, OrdinaryFunction, enter_ordinary_function, lend_function_parts,
    },
};

use super::{
    JitCode,
    runtime::{EXIT, JitState, Nesting, execute, finish, may_enter, may_run_nested},
};

/// What [`jit_call`] answers when it did nothing: compiled code runs the instruction with
/// `jit_step`.
pub(crate) const NOT_HANDLED: u32 = EXIT - 1;

/// `Call` with `argument_count` arguments, whose next instruction is at `next`. Answers the
/// `pc` to go on at, as `jit_step` does, or [`NOT_HANDLED`].
pub(crate) unsafe extern "C" fn jit_call(
    state: *mut JitState,
    next: u32,
    argument_count: u32,
    _: u32,
) -> u32 {
    // SAFETY: compiled code passes the state `execute` made, which outlives it.
    let state = unsafe { &mut *state };
    if state.panic.is_some() {
        return EXIT;
    }
    match catch_unwind(AssertUnwindSafe(|| {
        call(state, next, argument_count as usize)
    })) {
        Ok(answer) => answer,
        Err(payload) => {
            state.panic = Some(payload);
            EXIT
        }
    }
}

fn call(state: &mut JitState, next: u32, argument_count: usize) -> u32 {
    // SAFETY: the context outlives compiled code, which uses it only through helpers.
    let context = unsafe { &mut *state.context };
    let Some((function, parts, code)) = compiled_callee(context, argument_count) else {
        return NOT_HANDLED;
    };
    // What the interpreter's handler does first: the `pc` the frame goes on at.
    context.vm.frame_mut().pc = next;
    if let Err(error) = enter_ordinary_function(context, &function, parts, argument_count) {
        let flow = context.handle_error(error);
        return finish(state, flow);
    }
    if run_callee(state, context, &code) {
        return EXIT;
    }
    finish(state, std::ops::ControlFlow::Continue(()))
}

/// Runs the callee whose frame `enter_ordinary_function` pushed, in its compiled code `code`, as
/// `run_callees` would after asking `prepare` for the same code. Answers whether the run ended
/// (`state` has the outcome); if it did not, or if the callee cannot be run nested (see
/// [`may_enter`] and [`may_run_nested`]), `finish` goes on from the frames as they are.
fn run_callee(state: &mut JitState, context: &mut Context, code: &Rc<JitCode>) -> bool {
    let vm = &context.vm;
    if vm.frames.len() != state.frames_len + 1 || !may_enter(vm) || !may_run_nested(vm) {
        return false;
    }
    let flow = {
        let _depth = Nesting::enter(&raw mut context.vm.jit.nested);
        // A panic in the callee is resumed by `execute`, and caught by this helper's caller.
        execute(context, code, 0)
    };
    if let std::ops::ControlFlow::Break(record) = flow {
        state.outcome = Some(std::ops::ControlFlow::Break(record));
        return true;
    }
    false
}

/// The callee of a `Call` with `argument_count` arguments, and what its frame is made from, if
/// it is an ordinary function that may be called and its code is compiled. Changes nothing.
fn compiled_callee(
    context: &Context,
    argument_count: usize,
) -> Option<(JsObject, FunctionParts, Rc<JitCode>)> {
    let vm = &context.vm;
    let callee = vm.stack.calling_convention_get_function(argument_count);
    let object = callee.as_object()?;
    let function = object.try_downcast_ref::<OrdinaryFunction>()?;
    let code = function.code_boxed();
    if code.is_lazy() || code.is_class_constructor() || !code.jit.is_compiled() {
        return None;
    }
    // The interpreter's call checks the limits first, and an interrupt is cleared by the check
    // that throws it, which is left to it, as is a sample of the stack asked for.
    if context.runtime_limits_exceeded()
        || vm
            .requests
            .as_deref()
            .is_some_and(|requests| requests.flags.load(std::sync::atomic::Ordering::Relaxed) != 0)
    {
        return None;
    }
    // SAFETY: the callee is the value in the call's function slot, taken from the stack just
    // above, and the slot keeps it until the frame this makes is popped.
    let parts = unsafe { lend_function_parts(&function) };
    let jit_code = code.jit.code.get()?.clone();
    Some((object.clone(), parts, jit_code))
}
