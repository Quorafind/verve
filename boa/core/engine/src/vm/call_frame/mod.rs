//! `CallFrame`
//!
//! This module will provides everything needed to implement the `CallFrame`

mod lent;
#[cfg(test)]
mod tests;

pub(crate) use lent::Lent;

use super::{ActiveRunnable, HeapActiveRunnable};
use crate::{
    JsValue,
    builtins::iterable::StoredIteratorRecord,
    bytecompiler::Register,
    environments::EnvironmentStack,
    heap::{HeapBox, HeapOptCell},
    realm::Realm,
    vm::{CodeBlock, SourcePath},
};
use boa_ast::Position;
use boa_ast::scope::BindingLocator;
use boa_heap::Trace;
use boa_string::JsString;
use thin_vec::ThinVec;

bitflags::bitflags! {
    /// Flags associated with a [`CallFrame`].
    #[derive(Debug, Default, Clone, Copy)]
    pub(crate) struct CallFrameFlags: u8 {
        /// When we return from this [`CallFrame`] to stop execution and
        /// return from [`crate::Context::run()`], and leave the remaining [`CallFrame`]s unchanged.
        const EXIT_EARLY = 0b0000_0001;

        /// Was this [`CallFrame`] created from the `__construct__()` internal object method?
        const CONSTRUCT = 0b0000_0010;

        /// Does this [`CallFrame`] need to push registers on [`Vm::push_frame()`].
        const REGISTERS_ALREADY_PUSHED = 0b0000_0100;

        /// If the `this` value has been cached.
        const THIS_VALUE_CACHED = 0b0000_1000;
    }
}
#[derive(Debug, Clone, Eq, PartialEq)]
pub struct CallFrameLocation {
    pub function_name: JsString,
    pub path: SourcePath,
    pub position: Option<Position>,
}

/// A `CallFrame` holds the state of a function call.
#[derive(Debug, Trace)]
pub struct CallFrame {
    /// The code this frame runs. Lent by the callee for the frame of an ordinary function.
    pub(crate) code_block: Lent<HeapBox<CodeBlock>>,
    pub(crate) pc: u32,
    /// The frame pointer, points to the start of this frame's data in the stack
    /// (i.e., the `this` value position).
    pub(crate) fp: u32,
    pub(crate) argument_count: u32,
    pub(crate) env_fp: u32,

    /// The register pointer, points to the start of this frame's registers on the stack.
    pub(crate) rp: u32,

    // Iterators and their `[[Done]]` flags that must be closed when an abrupt completion is thrown.
    pub(crate) iterators: ThinVec<StoredIteratorRecord>,

    // The stack of bindings being updated.
    // SAFETY: Nothing in `BindingLocator` requires tracing, so this is safe.
    #[boa_heap(ignore)]
    pub(crate) binding_stack: ThinVec<BindingLocator>,

    /// How many iterations a loop has done.
    pub(crate) loop_iteration_count: u64,

    /// `[[ScriptOrModule]]`
    pub(crate) active_runnable: Lent<Option<HeapActiveRunnable>>,

    /// \[\[Environment\]\]
    pub(crate) environments: Lent<EnvironmentStack>,

    /// \[\[Realm\]\]
    pub(crate) realm: Lent<Realm>,

    // SAFETY: Nothing in `CallFrameFlags` requires tracing, so this is safe.
    #[boa_heap(ignore)]
    pub(crate) flags: CallFrameFlags,

    /// Caller destination register for register-range calls (`0` = discard, `u32::MAX` = legacy
    /// value-stack return convention).
    #[boa_heap(ignore)]
    pub(crate) ret_dst: u32,

    /// Per-function [`FeedbackVector`](super::feedback::FeedbackVector) cell, if allocated.
    pub(crate) feedback: HeapOptCell,
}

const _: () = {
    assert!(size_of::<Lent<HeapBox<CodeBlock>>>() == 16);
};

impl Clone for CallFrame {
    /// A frame whose handles are all its own, lent ones counted.
    fn clone(&self) -> Self {
        Self {
            code_block: self.code_block.duplicate(),
            pc: self.pc,
            fp: self.fp,
            argument_count: self.argument_count,
            env_fp: self.env_fp,
            rp: self.rp,
            iterators: self.iterators.clone(),
            binding_stack: self.binding_stack.clone(),
            loop_iteration_count: self.loop_iteration_count,
            active_runnable: self.active_runnable.duplicate(),
            environments: self.environments.duplicate(),
            realm: self.realm.duplicate(),
            flags: self.flags,
            ret_dst: self.ret_dst,
            feedback: self.feedback.clone(),
        }
    }
}

/// ---- `CallFrame` public API ----
impl CallFrame {
    /// Retrieves the [`CodeBlock`] of this call frame.
    #[inline]
    #[must_use]
    pub fn code_block(&self) -> &HeapBox<CodeBlock> {
        &self.code_block
    }

    /// Retrieves a tuple of `(`[`JsString`]`, `[`SourcePath`]`, `[`Position`]`)` to know the
    /// location of the call frame.
    #[inline]
    #[must_use]
    pub fn position(&self) -> CallFrameLocation {
        let source_info = &self.code_block.source_info;
        CallFrameLocation {
            function_name: source_info.function_name().clone(),
            path: source_info.map().path().clone(),
            // `self.pc` points past the currently executing instruction, so offset by -1
            // to stay inside its half-open `[start, end)` source map range.
            position: source_info.map().find(self.pc.saturating_sub(1)),
        }
    }
}

/// ---- `CallFrame` creation methods ----
impl CallFrame {
    pub(crate) const FUNCTION_PROLOGUE: u32 = 2;
    /// Sentinel `ret_dst` indicating that a register-range call discards its return value.
    pub(crate) const DISCARD_RET: u32 = 0;
    /// Sentinel `ret_dst` indicating legacy value-stack return convention.
    pub(crate) const LEGACY_STACK_RET: u32 = u32::MAX;
    pub(crate) const UNDEFINED_REGISTER_INDEX: usize = 0;
    pub(crate) const PROMISE_CAPABILITY_PROMISE_REGISTER_INDEX: usize = 1;
    pub(crate) const PROMISE_CAPABILITY_RESOLVE_REGISTER_INDEX: usize = 2;
    pub(crate) const PROMISE_CAPABILITY_REJECT_REGISTER_INDEX: usize = 3;
    pub(crate) const ASYNC_GENERATOR_OBJECT_REGISTER_INDEX: usize = 4;

    pub(crate) fn undefined_register() -> Register {
        Register::persistent(Self::UNDEFINED_REGISTER_INDEX as u32)
    }

    pub(crate) fn promise_capability_promise_register() -> Register {
        Register::persistent(Self::PROMISE_CAPABILITY_PROMISE_REGISTER_INDEX as u32)
    }

    pub(crate) fn promise_capability_resolve_register() -> Register {
        Register::persistent(Self::PROMISE_CAPABILITY_RESOLVE_REGISTER_INDEX as u32)
    }

    pub(crate) fn promise_capability_reject_register() -> Register {
        Register::persistent(Self::PROMISE_CAPABILITY_REJECT_REGISTER_INDEX as u32)
    }

    pub(crate) fn async_generator_object_register() -> Register {
        Register::persistent(Self::ASYNC_GENERATOR_OBJECT_REGISTER_INDEX as u32)
    }

    /// Creates a new `CallFrame` with the provided `CodeBlock`.
    pub(crate) fn new(
        code_block: HeapBox<CodeBlock>,
        active_runnable: Option<ActiveRunnable>,
        environments: EnvironmentStack,
        realm: Realm,
    ) -> Self {
        Self::with_handles(
            Lent::owned(code_block),
            Lent::owned(active_runnable.map(|r| r.to_heap())),
            Lent::owned(environments),
            Lent::owned(realm),
        )
    }

    /// Creates a new `CallFrame` from handles that may be lent by the callee.
    pub(crate) fn with_handles(
        code_block: Lent<HeapBox<CodeBlock>>,
        active_runnable: Lent<Option<HeapActiveRunnable>>,
        environments: Lent<EnvironmentStack>,
        realm: Lent<Realm>,
    ) -> Self {
        Self {
            pc: 0,
            fp: 0,
            env_fp: 0,
            argument_count: 0,
            rp: 0,
            iterators: ThinVec::new(),
            binding_stack: ThinVec::new(),
            code_block,
            loop_iteration_count: 0,
            active_runnable,
            environments,
            realm,
            flags: CallFrameFlags::empty(),
            ret_dst: Self::LEGACY_STACK_RET,
            feedback: HeapOptCell::none(),
        }
    }

    /// Makes the frame count the handles it was lent, so that it no longer depends on its callee
    /// staying on the stack.
    pub(crate) fn own_handles(&mut self) {
        self.code_block.make_owned();
        self.active_runnable.make_owned();
        self.environments.make_owned();
        self.realm.make_owned();
    }

    /// Updates a `CallFrame`'s `argument_count` field with the value provided.
    pub(crate) fn with_argument_count(mut self, count: u32) -> Self {
        self.argument_count = count;
        self
    }

    /// Updates a `CallFrame`'s `env_fp` field with the value provided.
    pub(crate) fn with_env_fp(mut self, env_fp: u32) -> Self {
        self.env_fp = env_fp;
        self
    }

    /// Updates a `CallFrame`'s `flags` field with the value provided.
    pub(crate) fn with_flags(mut self, flags: CallFrameFlags) -> Self {
        self.flags = flags;
        self
    }

    /// Attaches a `FeedbackVector` cell to this `CallFrame`.
    #[allow(dead_code)]
    pub(crate) fn with_feedback(self, feedback: Option<boa_heap::CellPtr>) -> Self {
        if let Some(cell) = feedback {
            self.feedback.set(cell);
        }
        self
    }

    /// Returns the index of `this` in the stack.
    pub(crate) fn this_index(&self) -> usize {
        self.fp as usize
    }

    /// Returns the index of the function in the stack.
    pub(crate) fn function_index(&self) -> usize {
        self.fp as usize + 1
    }

    /// Returns the range of the arguments in the stack.
    pub(crate) fn arguments_range(&self) -> std::ops::Range<usize> {
        let start = self.fp as usize + Self::FUNCTION_PROLOGUE as usize;
        start..start + self.argument_count as usize
    }

    /// Returns the frame pointer of this `CallFrame`.
    pub(crate) fn frame_pointer(&self) -> usize {
        self.fp as usize
    }

    /// Does this have the [`CallFrameFlags::EXIT_EARLY`] flag.
    pub(crate) fn exit_early(&self) -> bool {
        self.flags.contains(CallFrameFlags::EXIT_EARLY)
    }

    /// Set the [`CallFrameFlags::EXIT_EARLY`] flag.
    pub(crate) fn set_exit_early(&mut self, early_exit: bool) {
        self.flags.set(CallFrameFlags::EXIT_EARLY, early_exit);
    }

    /// Does this have the [`CallFrameFlags::CONSTRUCT`] flag.
    pub(crate) fn construct(&self) -> bool {
        self.flags.contains(CallFrameFlags::CONSTRUCT)
    }

    /// Does this [`CallFrame`] need to push registers on [`super::Vm::push_frame()`].
    pub(crate) fn registers_already_pushed(&self) -> bool {
        self.flags
            .contains(CallFrameFlags::REGISTERS_ALREADY_PUSHED)
    }

    /// Does this [`CallFrame`] have a cached `this` value.
    ///
    /// The cached value is placed in the `this` position.
    pub(crate) fn has_this_value_cached(&self) -> bool {
        self.flags.contains(CallFrameFlags::THIS_VALUE_CACHED)
    }
}

/// Indicates how a generator function that has been called/resumed should return.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Default)]
#[repr(u8)]
#[allow(missing_docs)]
pub enum GeneratorResumeKind {
    #[default]
    Normal = 0,
    Throw,
    Return,
}

impl From<GeneratorResumeKind> for JsValue {
    fn from(value: GeneratorResumeKind) -> Self {
        Self::new(value as u8)
    }
}

impl JsValue {
    /// Convert value to [`GeneratorResumeKind`].
    ///
    /// # Panics
    ///
    /// If not a integer type or not in the range `0..=2`.
    #[track_caller]
    pub(crate) fn to_generator_resume_kind(&self) -> GeneratorResumeKind {
        if let Some(value) = self.as_i32() {
            match value {
                0 => return GeneratorResumeKind::Normal,
                1 => return GeneratorResumeKind::Throw,
                2 => return GeneratorResumeKind::Return,
                _ => unreachable!("generator kind must be an integer between 1..=2, got {value}"),
            }
        }

        unreachable!("generator kind must be an integer type")
    }
}
