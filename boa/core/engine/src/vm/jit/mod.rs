//! A baseline JIT: hot bytecode functions compiled to native code with Cranelift.
//!
//! The design is that of a baseline ("Sparkplug"-style) compiler. Compiled code keeps the
//! interpreter's frame exactly: the same [`CallFrame`](crate::vm::CallFrame), the same
//! registers in the VM stack, the same `pc` at every helper call. So
//!
//! - an instruction compiled code does not do inline is run by the interpreter's own handler
//!   ([`runtime::jit_step`]), with the same result to the bit;
//! - leaving compiled code for the interpreter, at any instruction, is just returning — there is
//!   nothing to deoptimise;
//! - calls, returns, exceptions, the shadow stack, generators and the garbage collector all work
//!   as they do for the interpreter, because compiled code never makes a frame of its own: the
//!   interpreter's handler pushes the callee's frame, and if the callee is compiled its code
//!   runs nested under the caller's helper (to a bounded depth), else the caller returns to
//!   the interpreter's loop, which re-enters it when the callee has returned.
//!
//! What compiled code does inline is where the interpreter spends its time on plain code:
//! moving and storing registers, `int32` and `f64` arithmetic and comparisons, branches,
//! property accesses through per-access caches, and elements of dense arrays, with no dispatch
//! between instructions; fast helpers ([`helpers`]) do the common case of other frequent
//! instructions. See `docs/jit.md` in Verve for the design and the plan.
//!
//! The JIT is off unless the `jit` feature is built, and then can be switched off at run time
//! with [`JitOptions::enabled`] (or `BOA_JIT=0` in the environment).

#[cfg(any(not(target_pointer_width = "64"), feature = "jsvalue-enum"))]
compile_error!("the `jit` feature needs NaN-boxed values on a 64-bit target");

mod background;
mod call;
mod compiler;
mod helpers;
mod layout;
mod memory;
mod runtime;
mod stack_layout;
mod typed_elements;
mod typed_length;

#[cfg(test)]
mod tests;
#[cfg(test)]
mod tests_call_frame;
#[cfg(test)]
mod tests_calls;
#[cfg(test)]
mod tests_constructor_shape;
#[cfg(test)]
mod tests_elements;
#[cfg(test)]
mod tests_entries;
#[cfg(test)]
mod tests_iterators;
#[cfg(test)]
mod tests_prototype_cache;
#[cfg(test)]
mod tests_typed_elements;
#[cfg(test)]
mod tests_typed_length;

use std::{
    cell::{Cell, OnceCell},
    fmt,
    ops::ControlFlow,
    panic::{AssertUnwindSafe, catch_unwind},
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};

#[cfg(not(test))]
use std::sync::atomic::AtomicU8;

use crate::{
    Context,
    vm::{
        CodeBlock, CompletionRecord,
        options::{self, DeoptStress, TierMode},
    },
};

use self::{
    compiler::CompileError,
    memory::{ExecutableCode, LiveCode},
    runtime::{EntryFn, may_enter},
};

/// How the JIT behaves. Set it with [`Context::jit_options_mut`].
#[allow(
    clippy::struct_excessive_bools,
    reason = "independent runtime configuration flags"
)]
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct JitOptions {
    /// Whether hot functions are compiled, and compiled code runs.
    pub enabled: bool,
    /// How hot a function gets before it is compiled: one for each call, return to it and loop
    /// iteration in it. `0` compiles a function the first time it runs.
    pub threshold: u32,
    /// Functions with more bytecode than this, in bytes, are never compiled.
    pub max_bytecode_len: usize,
    /// How much machine code, in bytes rounded up to pages, may be mapped at once. Code is
    /// unmapped when its function is collected, which gives the bytes back.
    pub max_live_code_bytes: usize,
    /// How much machine code, in bytes rounded up to pages, a context may compile in its
    /// lifetime, given back or not: a bound on the time and memory compiling can take.
    pub max_total_code_bytes: usize,
    /// How many functions a context may compile in its lifetime.
    pub max_compiled_functions: u64,
    /// Whether every element access is compiled with the inline typed-array path. Off, only the
    /// accesses at which the interpreter has met a typed array get it (the path costs about 35
    /// basic blocks for each access, and most code never meets one); the others go through the
    /// helper, which gives the same results. Tests turn it on.
    pub typed_elements_everywhere: bool,
    /// Whether hot functions are compiled on a background thread so compilation does not stall
    /// JavaScript execution. Ignored when `threshold == 0`, which compiles inline before the
    /// function first runs.
    pub background: bool,
    /// Execution tiering policy override, read from `BOA_TIER`.
    pub tier: TierMode,
    /// Whether T2 optimization compiles synchronously on the JS thread, read from `BOA_T2_SYNC`.
    pub t2_sync: bool,
    /// Guard failure stress mode for deoptimization testing, read from `BOA_DEOPT_STRESS`.
    pub deopt_stress: DeoptStress,
    /// Whether returning from a T2 function invalidates its code to stress lazy deoptimization,
    /// read from `BOA_INVALIDATE_STRESS`.
    pub invalidate_stress: bool,
}

impl Default for JitOptions {
    fn default() -> Self {
        Self {
            enabled: true,
            threshold: 1000,
            max_bytecode_len: 32 * 1024,
            max_live_code_bytes: 64 * 1024 * 1024,
            max_total_code_bytes: 256 * 1024 * 1024,
            max_compiled_functions: 10_000,
            typed_elements_everywhere: false,
            background: true,
            tier: TierMode::Default,
            t2_sync: false,
            deopt_stress: DeoptStress::Off,
            invalidate_stress: false,
        }
    }
}

impl JitOptions {
    /// The defaults, with environment overrides applied.
    ///
    /// Legacy variables apply first: `BOA_JIT=0` (or `off`, `false`, `no`) disables the JIT,
    /// `BOA_JIT_THRESHOLD=<n>` sets [`JitOptions::threshold`], `BOA_JIT_TYPED_ALL=1` sets
    /// [`JitOptions::typed_elements_everywhere`], and `BOA_JIT_BACKGROUND=0` compiles inline.
    ///
    /// Unified runtime mode variables apply next: `BOA_TIER` (`default`, `t0`, `t1-eager`,
    /// `t2-eager`), `BOA_T2_SYNC=1`, `BOA_DEOPT_STRESS`, and `BOA_INVALIDATE_STRESS=1`.
    #[must_use]
    pub fn from_env() -> Self {
        Self::from_lookup(|key| std::env::var(key).ok())
    }

    /// Applies a [`TierMode`] override to [`Self::tier`], [`Self::enabled`], [`Self::threshold`],
    /// and [`Self::background`].
    pub const fn apply_tier(&mut self, tier: TierMode) {
        self.tier = tier;
        match tier {
            TierMode::Default => {}
            TierMode::T0 => {
                self.enabled = false;
            }
            TierMode::T1Eager | TierMode::T2Eager => {
                self.enabled = true;
                self.threshold = 0;
                self.background = false;
            }
        }
    }

    pub(crate) fn from_lookup<F>(lookup: F) -> Self
    where
        F: Fn(&str) -> Option<String>,
    {
        let mut options = Self::default();
        if let Some(value) = lookup("BOA_JIT") {
            options.enabled = !matches!(value.trim(), "0" | "off" | "false" | "no");
        }
        if let Some(threshold) =
            lookup("BOA_JIT_THRESHOLD").and_then(|value| value.trim().parse().ok())
        {
            options.threshold = threshold;
        }
        if let Some(value) = lookup("BOA_JIT_TYPED_ALL") {
            options.typed_elements_everywhere =
                !matches!(value.trim(), "" | "0" | "off" | "false" | "no");
        }
        if let Some(value) = lookup("BOA_JIT_BACKGROUND") {
            options.background = !matches!(value.trim(), "0" | "off" | "false" | "no");
        }

        if let Some(tier) = lookup("BOA_TIER").and_then(|value| TierMode::parse(&value)) {
            options.apply_tier(tier);
        }
        if lookup("BOA_T2_SYNC")
            .as_deref()
            .and_then(options::parse_env_bool)
            .unwrap_or(false)
        {
            options.t2_sync = true;
            options.background = false;
        }
        if let Some(stress) =
            lookup("BOA_DEOPT_STRESS").and_then(|value| DeoptStress::parse(&value))
        {
            options.deopt_stress = stress;
        }
        if lookup("BOA_INVALIDATE_STRESS")
            .as_deref()
            .and_then(options::parse_env_bool)
            .unwrap_or(false)
        {
            options.invalidate_stress = true;
        }
        options
    }
}

/// What the JIT has done in a context, from [`Context::jit_stats`].
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct JitStats {
    /// Functions compiled.
    pub compiled: u64,
    /// Functions found hot that could not be compiled (generators, async functions, functions
    /// too large, …); they stay interpreted.
    pub rejected: u64,
    /// Times compiled code was entered.
    pub entries: u64,
    /// Bytes of machine code compiled in the context's lifetime, rounded up to pages.
    pub code_bytes: usize,
    /// Bytes of machine code mapped now, rounded up to pages.
    pub live_code_bytes: usize,
    /// Functions whose machine code is mapped now.
    pub live_functions: usize,
    /// Time spent compiling.
    pub compile_time: Duration,
}

/// Why the JIT is off for the whole process, whatever the options say.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JitUnavailable {
    /// The code generator panicked once; it is not trusted again.
    CompilerPanicked,
    /// The host refused executable memory (a policy such as Windows' Arbitrary Code Guard, or
    /// macOS' hardened runtime without the entitlement), or Cranelift has no backend for it.
    NoExecutableMemory,
}

/// Why the JIT is off for the whole process, if it is. Once it is, it stays off: compiling
/// would fail the same way again, at the cost of a full compile each time.
#[must_use]
pub fn jit_unavailable() -> Option<JitUnavailable> {
    match latch::get() {
        latch::COMPILER_PANICKED => Some(JitUnavailable::CompilerPanicked),
        latch::NO_EXECUTABLE_MEMORY => Some(JitUnavailable::NoExecutableMemory),
        _ => None,
    }
}

/// Whether property and element accesses compile inline on this thread. The layout they read is
/// checked once per thread against a real object — at that thread's first compile, or at the
/// first call here, whichever comes first — and the answer is kept. When it is not, compiled
/// code still runs, and every property access is a call to a fast helper instead.
#[must_use]
pub fn object_layout_checked() -> bool {
    layout::object_layout().is_some()
}

/// The process-wide switch behind [`jit_unavailable`]. Tests keep it per thread, so a test that
/// trips it does not switch the JIT off for the tests running beside it.
mod latch {
    pub(super) const AVAILABLE: u8 = 0;
    pub(super) const COMPILER_PANICKED: u8 = 1;
    pub(super) const NO_EXECUTABLE_MEMORY: u8 = 2;

    #[cfg(not(test))]
    static LATCH: super::AtomicU8 = super::AtomicU8::new(AVAILABLE);

    #[cfg(not(test))]
    pub(super) fn get() -> u8 {
        LATCH.load(super::Ordering::Relaxed)
    }

    /// Switches the JIT off for good, keeping the first reason.
    #[cfg(not(test))]
    pub(super) fn set(reason: u8) {
        let _ = LATCH.compare_exchange(
            AVAILABLE,
            reason,
            super::Ordering::Relaxed,
            super::Ordering::Relaxed,
        );
    }

    #[cfg(test)]
    thread_local! {
        static LATCH: std::cell::Cell<u8> = const { std::cell::Cell::new(AVAILABLE) };
    }

    #[cfg(test)]
    pub(super) fn get() -> u8 {
        LATCH.with(std::cell::Cell::get)
    }

    #[cfg(test)]
    pub(super) fn set(reason: u8) {
        LATCH.with(|latch| {
            if latch.get() == AVAILABLE {
                latch.set(reason);
            }
        });
    }

    #[cfg(test)]
    pub(super) fn reset() {
        LATCH.with(|latch| latch.set(AVAILABLE));
    }
}

/// The JIT's state in a [`Vm`](crate::vm::Vm).
#[derive(Debug)]
pub(crate) struct JitVm {
    pub(crate) options: JitOptions,
    pub(crate) stats: JitStats,
    /// Set when the frame on top may have changed or got hotter, so the interpreter's loop
    /// asks [`try_enter`] whether to run compiled code.
    pub(crate) pending: bool,
    /// How many compiled functions run nested on the native stack, called from compiled code
    /// without returning to the interpreter's loop.
    pub(crate) nested: u32,
    /// The machine code the context's functions have mapped now; each function's code gives
    /// its pages back here when it is dropped.
    live: Rc<LiveCode>,
    /// Set on drop so queued background compiles for this context are skipped without blocking
    /// teardown.
    cancelled: Arc<AtomicBool>,
    /// Number of background compilations currently queued or running for this context.
    in_flight: Arc<AtomicUsize>,
}

impl Drop for JitVm {
    fn drop(&mut self) {
        self.cancelled.store(true, Ordering::Relaxed);
    }
}

impl JitVm {
    pub(crate) fn new() -> Self {
        Self {
            options: JitOptions::from_env(),
            stats: JitStats::default(),
            pending: false,
            nested: 0,
            live: Rc::default(),
            cancelled: Arc::new(AtomicBool::new(false)),
            in_flight: Arc::new(AtomicUsize::new(0)),
        }
    }

    /// Whether the limits leave room for another function.
    fn has_room(&self) -> bool {
        let options = &self.options;
        self.stats.compiled < options.max_compiled_functions
            && self.stats.code_bytes < options.max_total_code_bytes
            && self.live.bytes() < options.max_live_code_bytes
    }
}

/// Compiled code for a code block, and where it can be entered.
pub(crate) struct JitCode {
    code: ExecutableCode,
    /// The `pc` each block starts at, in order: a block's index is its position here.
    block_pcs: Box<[u32]>,
    /// The caches of the property accesses the code does inline, which it points to.
    #[allow(dead_code, reason = "kept for the code, which reads and writes them")]
    sites: Box<[Box<layout::SiteCache>]>,
}

impl fmt::Debug for JitCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("JitCode")
            .field("code", &self.code)
            .field("blocks", &self.block_pcs.len())
            .field("sites", &self.sites.len())
            .finish()
    }
}

impl JitCode {
    fn entry(&self) -> EntryFn {
        // SAFETY: the code starts with the compiled function, whose signature is `EntryFn`.
        unsafe { std::mem::transmute::<*const u8, EntryFn>(self.code.as_ptr()) }
    }

    /// The index of the block that starts at `pc`, if one does.
    pub(crate) fn block_for_pc(&self, pc: u32) -> Option<u32> {
        self.block_pcs
            .binary_search(&pc)
            .ok()
            .map(|index| index as u32)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tier {
    Interpreted,
    Compiling,
    Compiled,
    Rejected,
}

/// A code block's JIT state: how hot it is, and its compiled code.
pub(crate) struct JitSlot {
    hotness: Cell<u32>,
    tier: Cell<Tier>,
    code: OnceCell<Rc<JitCode>>,
    pending: OnceCell<Arc<background::Pending>>,
    /// Whether the interpreter has read or written an element of a typed array in this function:
    /// the compiler gives its element accesses the inline typed-array path only then. (Per
    /// function, not per site: a function that is entered in the middle of a loop has not run
    /// the sites after the loop yet, and they would stay with the helper.)
    saw_typed: Cell<bool>,
}

impl Default for JitSlot {
    fn default() -> Self {
        Self {
            hotness: Cell::new(0),
            tier: Cell::new(Tier::Interpreted),
            code: OnceCell::new(),
            pending: OnceCell::new(),
            saw_typed: Cell::new(false),
        }
    }
}

impl Clone for JitSlot {
    /// A copy of a code block starts cold.
    fn clone(&self) -> Self {
        Self::default()
    }
}

impl fmt::Debug for JitSlot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("JitSlot")
            .field("hotness", &self.hotness.get())
            .field("tier", &self.tier.get())
            .finish_non_exhaustive()
    }
}

impl JitSlot {
    /// Records that the interpreter met a typed array at an element access of this function: a
    /// store on a path that already did far more.
    pub(crate) fn note_typed_element(&self) {
        self.saw_typed.set(true);
    }

    /// Whether the interpreter has met a typed array at an element access of this function.
    pub(crate) fn saw_typed_element(&self) -> bool {
        self.saw_typed.get()
    }

    /// Whether a queued background compilation for this block has finished.
    fn is_pending_ready(&self) -> bool {
        self.pending.get().is_some_and(|pending| pending.is_ready())
    }

    /// Whether the loop counter should ask [`try_enter`] about this block: it may yet be
    /// compiled, its background compile just finished, or it is already compiled.
    pub(crate) fn wants_entry(&self) -> bool {
        match self.tier.get() {
            Tier::Interpreted | Tier::Compiled => true,
            Tier::Compiling => self.is_pending_ready(),
            Tier::Rejected => false,
        }
    }

    /// Whether the block's code is compiled and can be run.
    pub(crate) fn is_compiled(&self) -> bool {
        self.tier.get() == Tier::Compiled && self.code.get().is_some()
    }
}

/// Called by the interpreter's loop when [`JitVm::pending`] is set: counts the frame on top
/// hotter, compiles it when it is hot enough, and runs its compiled code if there is a block at
/// its `pc`. `None` is to go on interpreting.
#[inline(never)]
pub(crate) fn try_enter(context: &mut Context) -> Option<ControlFlow<CompletionRecord>> {
    let (code, block) = prepare(context)?;
    Some(runtime::execute(context, &code, block))
}

/// The bytecode size up to which a function that native code calls stays interpreted (a callback
/// that returns a constant is 24 bytes, `x => x` 37, `v => v + 1` 55): see "Where a call goes".
const TINY_CALLBACK_BYTES: usize = 40;

/// Counts the frame on top hotter and compiles it when it is hot enough. Returns its compiled
/// code and the block that starts at its `pc`, if it has both.
pub(crate) fn prepare(context: &mut Context) -> Option<(Rc<JitCode>, u32)> {
    // The dummy frame at the bottom never runs code.
    if !may_enter(&context.vm) || context.vm.frames.len() <= 1 {
        return None;
    }
    let frame = context.vm.frame();
    let pc = frame.pc;
    let code_block: *const CodeBlock = &raw const **frame.code_block();
    // SAFETY: the frame on top keeps its code block alive, and nothing here pops it.
    let code_block = unsafe { &*code_block };
    // A callback that native code calls is entered and left once per call, and compiled code pays
    // more for that than interpreting a callee of a few instructions costs.
    if pc == 0 && frame.exit_early() && code_block.bytecode.bytes.len() <= TINY_CALLBACK_BYTES {
        return None;
    }
    let slot = &code_block.jit;
    let code = match slot.tier.get() {
        Tier::Rejected => return None,
        Tier::Compiled => slot.code.get()?.clone(),
        Tier::Compiling => finish_background(context, slot)?,
        Tier::Interpreted => {
            let hotness = slot.hotness.get().saturating_add(1);
            slot.hotness.set(hotness);
            if hotness <= context.vm.jit.options.threshold {
                return None;
            }
            let options = context.vm.jit.options;
            if options.background && options.threshold > 0 {
                queue_slot(context, code_block);
                return None;
            }
            compile_slot(context, code_block)?
        }
    };
    // A call enters at the start, which is always the first block.
    let block = if pc == 0 { 0 } else { code.block_for_pc(pc)? };
    Some((code, block))
}

/// Retries queuing after this many calls/iterations when the worker queue is busy.
const BACKOFF_CALLS: u32 = 64;

/// Snapshots `code_block` and queues it for background compilation without blocking the JS thread.
#[cold]
fn queue_slot(context: &mut Context, code_block: &CodeBlock) {
    let options = context.vm.jit.options;
    let slot = &code_block.jit;
    let jit = &mut context.vm.jit;
    if latch::get() != latch::AVAILABLE
        || !jit.has_room()
        || code_block.bytecode.bytes.len() > options.max_bytecode_len
    {
        slot.tier.set(Tier::Rejected);
        jit.stats.rejected += 1;
        return;
    }
    if jit.in_flight.load(Ordering::Relaxed) >= background::MAX_IN_FLIGHT {
        slot.hotness
            .set(options.threshold.saturating_sub(BACKOFF_CALLS));
        return;
    }
    let input = compiler::snapshot(code_block, options);
    if let Some(pending) = background::enqueue(
        input,
        Arc::clone(&jit.cancelled),
        Arc::clone(&jit.in_flight),
    ) {
        slot.pending.get_or_init(|| pending);
        slot.tier.set(Tier::Compiling);
    } else {
        slot.hotness
            .set(options.threshold.saturating_sub(BACKOFF_CALLS));
    }
}

/// Polls a background compilation and maps its executable code on the JS thread once ready.
fn finish_background(context: &mut Context, slot: &JitSlot) -> Option<Rc<JitCode>> {
    if !slot.is_pending_ready() {
        return None;
    }
    let outcome = slot.pending.get().and_then(|pending| pending.take());
    let jit = &mut context.vm.jit;
    match outcome {
        Some(background::Outcome::Ready(bytes)) => {
            jit.stats.compile_time += bytes.elapsed;
            if latch::get() != latch::AVAILABLE || !jit.has_room() {
                slot.tier.set(Tier::Rejected);
                jit.stats.rejected += 1;
                return None;
            }
            match compiler::finish(bytes, &jit.live) {
                Ok(code) => {
                    jit.stats.compiled += 1;
                    jit.stats.code_bytes += code.code.mapped_len();
                    let code = Rc::new(code);
                    slot.tier.set(Tier::Compiled);
                    slot.code.get_or_init(|| code.clone());
                    Some(code)
                }
                Err(error) => {
                    if let CompileError::Unavailable(_) = error {
                        latch::set(latch::NO_EXECUTABLE_MEMORY);
                    }
                    slot.tier.set(Tier::Rejected);
                    jit.stats.rejected += 1;
                    None
                }
            }
        }
        Some(background::Outcome::Rejected(error)) => {
            if let CompileError::Unavailable(_) = error {
                latch::set(latch::NO_EXECUTABLE_MEMORY);
            }
            slot.tier.set(Tier::Rejected);
            jit.stats.rejected += 1;
            None
        }
        Some(background::Outcome::Panicked) => {
            latch::set(latch::COMPILER_PANICKED);
            slot.tier.set(Tier::Rejected);
            jit.stats.rejected += 1;
            None
        }
        None => {
            slot.tier.set(Tier::Rejected);
            None
        }
    }
}

/// Compiles a code block that got hot inline, or marks it rejected.
#[cold]
fn compile_slot(context: &mut Context, code_block: &CodeBlock) -> Option<Rc<JitCode>> {
    let options = context.vm.jit.options;
    let slot = &code_block.jit;
    let jit = &mut context.vm.jit;
    if latch::get() != latch::AVAILABLE || !jit.has_room() {
        slot.tier.set(Tier::Rejected);
        jit.stats.rejected += 1;
        return None;
    }
    let start = std::time::Instant::now();
    // A panic in the code generator is a bug in it, not in the script: the function
    // stays interpreted, and nothing is compiled again in this process.
    let compiled = catch_unwind(AssertUnwindSafe(|| {
        compiler::compile(code_block, &options, &jit.live)
    }));
    jit.stats.compile_time += start.elapsed();
    match compiled {
        Ok(Ok(code)) => {
            jit.stats.compiled += 1;
            jit.stats.code_bytes += code.code.mapped_len();
            let code = Rc::new(code);
            slot.tier.set(Tier::Compiled);
            slot.code.get_or_init(|| code.clone());
            Some(code)
        }
        Ok(Err(error)) => {
            if let CompileError::Unavailable(_) = error {
                latch::set(latch::NO_EXECUTABLE_MEMORY);
            }
            slot.tier.set(Tier::Rejected);
            jit.stats.rejected += 1;
            None
        }
        Err(_panic) => {
            latch::set(latch::COMPILER_PANICKED);
            slot.tier.set(Tier::Rejected);
            jit.stats.rejected += 1;
            None
        }
    }
}

impl Context {
    /// The JIT's options for this context.
    #[must_use]
    pub fn jit_options(&self) -> &JitOptions {
        &self.vm.jit.options
    }

    /// The JIT's options for this context, to change. Turning it off stops compiled code from
    /// running from then on; what was compiled is kept.
    pub fn jit_options_mut(&mut self) -> &mut JitOptions {
        &mut self.vm.jit.options
    }

    /// What the JIT has done in this context.
    #[must_use]
    pub fn jit_stats(&self) -> JitStats {
        let jit = &self.vm.jit;
        JitStats {
            live_code_bytes: jit.live.bytes(),
            live_functions: jit.live.functions(),
            ..jit.stats
        }
    }
}

#[cfg(test)]
mod option_tests {
    use boa_parser::Source;

    use super::{DeoptStress, JitOptions, TierMode};
    use crate::Context;

    #[test]
    fn legacy_env_vars_keep_original_semantics() {
        let options = JitOptions::from_lookup(|key| match key {
            "BOA_JIT" | "BOA_JIT_BACKGROUND" => Some("0".to_string()),
            "BOA_JIT_THRESHOLD" => Some("42".to_string()),
            "BOA_JIT_TYPED_ALL" => Some("1".to_string()),
            _ => None,
        });
        assert!(!options.enabled);
        assert_eq!(options.threshold, 42);
        assert!(options.typed_elements_everywhere);
        assert!(!options.background);
        assert_eq!(options.tier, TierMode::Default);
        assert!(!options.t2_sync);
        assert_eq!(options.deopt_stress, DeoptStress::Off);
        assert!(!options.invalidate_stress);
    }

    #[test]
    fn tier_t0_disables_jit_even_when_boa_jit_is_on() {
        let options = JitOptions::from_lookup(|key| match key {
            "BOA_JIT" => Some("1".to_string()),
            "BOA_TIER" => Some("t0".to_string()),
            _ => None,
        });
        assert_eq!(options.tier, TierMode::T0);
        assert!(!options.enabled);
    }

    #[test]
    fn tier_eager_modes_enable_sync_zero_threshold_compile() {
        for (raw, expected) in [
            ("t1-eager", TierMode::T1Eager),
            ("t2-eager", TierMode::T2Eager),
        ] {
            let options = JitOptions::from_lookup(|key| match key {
                "BOA_JIT" => Some("0".to_string()),
                "BOA_JIT_THRESHOLD" => Some("500".to_string()),
                "BOA_JIT_BACKGROUND" => Some("1".to_string()),
                "BOA_TIER" => Some(raw.to_string()),
                _ => None,
            });
            assert_eq!(options.tier, expected);
            assert!(options.enabled);
            assert_eq!(options.threshold, 0);
            assert!(!options.background);
        }
    }

    #[test]
    fn t2_sync_deopt_and_invalidate_stress_env_parsing() {
        let options = JitOptions::from_lookup(|key| match key {
            "BOA_T2_SYNC" => Some("1".to_string()),
            "BOA_DEOPT_STRESS" => Some("random:99:0.5".to_string()),
            "BOA_INVALIDATE_STRESS" => Some("true".to_string()),
            _ => None,
        });
        assert!(options.t2_sync);
        assert!(!options.background);
        assert_eq!(
            options.deopt_stress,
            DeoptStress::Random {
                seed: 99,
                probability: 0.5,
            }
        );
        assert!(options.invalidate_stress);

        let invalid = JitOptions::from_lookup(|key| match key {
            "BOA_TIER" => Some("unknown".to_string()),
            "BOA_T2_SYNC" => Some("bogus".to_string()),
            "BOA_DEOPT_STRESS" => Some("random:1:5.0".to_string()),
            "BOA_INVALIDATE_STRESS" => Some("maybe".to_string()),
            _ => None,
        });
        assert_eq!(invalid, JitOptions::default());
    }

    #[test]
    fn tier_t0_and_t1_eager_control_compilation_behavior() {
        let source = "function add(a, b) { return a + b; } add(20, 22)";

        let mut t0 = Context::default();
        *t0.jit_options_mut() =
            JitOptions::from_lookup(|key| (key == "BOA_TIER").then(|| "t0".to_string()));
        let t0_val = t0.eval(Source::from_bytes(source)).expect("t0 evaluates");
        assert_eq!(t0_val.as_number(), Some(42.0));
        assert_eq!(t0.jit_stats().compiled, 0);
        assert_eq!(t0.jit_stats().entries, 0);

        let mut eager = Context::default();
        *eager.jit_options_mut() =
            JitOptions::from_lookup(|key| (key == "BOA_TIER").then(|| "t1-eager".to_string()));
        let eager_val = eager
            .eval(Source::from_bytes(source))
            .expect("t1-eager evaluates");
        assert_eq!(eager_val.as_number(), Some(42.0));
        assert!(
            eager.jit_stats().compiled >= 1 && eager.jit_stats().entries >= 1,
            "expected immediate synchronous compile under t1-eager: {:?}",
            eager.jit_stats()
        );
    }
}
