//! Concrete per-`Vm` JIT state (`BoaJitState`) and static [`JitHooks`] wiring.

use std::any::Any;

use boa_heap::Visitor;

use boa_core::{
    Context, JsObject, JsResult, JsValue,
    vm::jit::{DirectT2Callback, JitHooks, JitOptions, JitState, JitStats},
};

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
use {
    crate::opt::{
        bg::BgOptState,
        runtime::{ActiveT2Safepoint, MAX_DEOPT_SLOTS, T2ExecCtx},
    },
    boa_core::heap::TracedValue,
    boa_core::vm::cache_ir::CacheIrStub,
};

use super::BaselineEngine;

/// Concrete per-`Vm` state owning the T1 baseline engine, T2 safepoint/pin stacks, and background
/// T2 compilation queue.
#[derive(Debug)]
pub(crate) struct BoaJitState {
    pub(crate) baseline: BaselineEngine,
    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    pub(crate) active_t2_safepoints: Vec<ActiveT2Safepoint>,
    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    pub(crate) active_t2_execs: Vec<*const T2ExecCtx>,
    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    pub(crate) t2_rc_pin_pool: Vec<TracedValue>,
    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    pub(crate) t2_shared_deopt_buf: Box<[u64; MAX_DEOPT_SLOTS]>,
    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    pub(crate) bg_opt: BgOptState,
    /// Per-GC-epoch direct-mapped cache mapping `ShapeCell` address -> `ElementsCell` raw bits
    /// (`[orig_shape, proto_validity_or_null, key_0..key_{N-1}]`) for zero-alloc `for...in`.
    /// Automatically invalidated whenever `heap.stats().collections` advances (zero GC rooting).
    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    pub(crate) for_in_cache_epoch: u64,
    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    pub(crate) for_in_cache: [(usize, u64); 64],
}

impl BoaJitState {
    #[must_use]
    pub(crate) fn new(options: &JitOptions) -> Self {
        Self {
            baseline: BaselineEngine::new(options),
            #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
            active_t2_safepoints: Vec::new(),
            #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
            active_t2_execs: Vec::new(),
            #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
            t2_rc_pin_pool: Vec::new(),
            #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
            t2_shared_deopt_buf: Box::new([0u64; MAX_DEOPT_SLOTS]),
            #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
            bg_opt: BgOptState::new(),
            #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
            for_in_cache_epoch: u64::MAX,
            #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
            for_in_cache: [(0, 0); 64],
        }
    }
}

impl JitState for BoaJitState {
    #[inline]
    fn as_any(&self) -> &dyn Any {
        self
    }

    #[inline]
    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }

    #[inline]
    fn stats(&self) -> JitStats {
        self.baseline.stats()
    }

    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    #[inline]
    fn compile_ic_stub(&mut self, stub: &CacheIrStub, char_table_ptr: usize) -> usize {
        self.baseline.compile_ic_stub(stub, char_table_ptr)
    }

    #[inline]
    fn trace_roots(&self, visitor: &mut Visitor) {
        #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
        {
            if !self.active_t2_safepoints.is_empty() {
                crate::opt::runtime::trace_active_t2_safepoints(
                    &self.active_t2_safepoints,
                    visitor,
                );
            }
            if !self.active_t2_execs.is_empty() {
                crate::opt::native_call::trace_active_t2_execs(&self.active_t2_execs, visitor);
            }
            self.bg_opt.trace_roots(visitor);
        }
        #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
        let _ = visitor;
    }

    fn flush_code_caches(&mut self) {
        #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
        {
            self.baseline.ic_stubs.clear();
            self.bg_opt.clear_in_flight();
            self.t2_rc_pin_pool.clear();
            self.t2_rc_pin_pool.shrink_to_fit();
            self.for_in_cache_epoch = u64::MAX;
            self.for_in_cache = [(0, 0); 64];
        }
        boa_mir::lower::clear_thread_caches();
    }
}

/// Returns an immutable reference to the concrete [`BoaJitState`] installed on `context.vm`.
#[inline]
#[must_use]
pub(crate) fn jit_state(context: &Context) -> &BoaJitState {
    context
        .vm
        .jit_state
        .as_any()
        .downcast_ref::<BoaJitState>()
        .expect("Vm::jit_state must be BoaJitState")
}

/// Returns a mutable reference to the concrete [`BoaJitState`] installed on `context.vm`.
#[inline]
#[must_use]
pub(crate) fn jit_state_mut(context: &mut Context) -> &mut BoaJitState {
    context
        .vm
        .jit_state
        .as_any_mut()
        .downcast_mut::<BoaJitState>()
        .expect("Vm::jit_state must be BoaJitState")
}

fn create_state(options: &JitOptions) -> Box<dyn JitState> {
    Box::new(BoaJitState::new(options))
}

fn poll_bg_compiles(context: &mut Context) {
    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    crate::opt::bg::poll_bg_compiles(context);
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
    let _ = context;
}

fn clear_thread_caches() {
    boa_mir::lower::clear_thread_caches();
}

fn create_direct_callback(callback: JsObject) -> Option<Box<dyn DirectT2Callback>> {
    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    {
        Some(Box::new(crate::opt::direct::DirectT2CallbackImpl::new(
            callback,
        )))
    }
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
    {
        let _ = callback;
        None
    }
}

fn try_for_each_dense_t2(
    o: &JsObject,
    len: u64,
    callback: &JsObject,
    this_arg: &JsValue,
    context: &mut Context,
) -> JsResult<u64> {
    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    {
        crate::opt::direct::try_for_each_dense_t2(o, len, callback, this_arg, context)
    }
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
    {
        let _ = (o, len, callback, this_arg, context);
        Ok(0)
    }
}

fn try_regexp_replace_t2(
    subject: &boa_core::JsString,
    stride: usize,
    flat_spans: &[u32],
    start_match_idx: usize,
    callable: &JsObject,
    out_latin1: &mut Vec<u8>,
    next_source_pos: &mut usize,
    context: &mut Context,
) -> JsResult<(usize, Option<boa_core::JsString>)> {
    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    {
        crate::opt::direct::try_regexp_replace_latin1_t2(
            subject,
            stride,
            flat_spans,
            start_match_idx,
            callable,
            out_latin1,
            next_source_pos,
            context,
        )
    }
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
    {
        let _ = (
            subject,
            stride,
            flat_spans,
            callable,
            out_latin1,
            next_source_pos,
            context,
        );
        Ok((start_match_idx, None))
    }
}

fn try_call_js_fast(
    callee: &JsObject,
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> Option<JsResult<JsValue>> {
    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    {
        crate::opt::direct::try_call_js_fast(callee, this, args, context)
    }
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
    {
        let _ = (callee, this, args, context);
        None
    }
}

/// Builds the concrete [`JitHooks`] table backed by the T1/T2 JIT implementation.
#[must_use]
pub(crate) const fn boa_jit_hooks() -> JitHooks {
    JitHooks {
        create_state,
        try_enter_t1: super::try_enter_t1,
        poll_bg_compiles,
        clear_thread_caches,
        create_direct_callback,
        try_for_each_dense_t2,
        try_regexp_replace_t2,
        try_call_js_fast,
    }
}
